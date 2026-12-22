//! Better Lyrics' hub: Apple Music's, Spicy Lyrics', lrc.red's, QQ Music's,
//! KuGou's and LRCLIB's lyrics in one answer, behind a day's pass that only
//! Cloudflare's check in a browser gives, which `crate::pass_check` runs.

use std::{
    borrow::Cow,
    collections::HashSet,
    sync::LazyLock,
    time::{Duration, Instant},
};

use base64::Engine as _;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{Lyrics, Source, formats, site_cache::SiteCache, sites};
use crate::{
    api::Track,
    site_pass::{Miss, Pass, Rules, SitePass},
};

pub const HOST: &str = "lyrics.api.dacubeking.com";
pub const CHALLENGE_URL: &str = "https://lyrics.api.dacubeking.com/challenge";
const LYRICS_URL: &str = "https://lyrics.api.dacubeking.com/v2/lyrics";
const VERIFY_URL: &str = "https://lyrics.api.dacubeking.com/verify-turnstile";
/// The answer streams in as each site replies, as Better Lyrics allows.
const DEADLINE: Duration = Duration::from_secs(8);
/// How long a song waits on a check under way before going without the hub.
const PASS_WAIT: Duration = Duration::from_secs(5);
/// So a check that never reports back can't keep songs waiting or unkept.
const RENEWAL_LIMIT: Duration = Duration::from_secs(60);

/// The sites' lyrics, best first in each kind.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Found {
    /// Apple Music's lyrics and those like them.
    pub apple: Vec<Lyrics>,
    pub others: Vec<Lyrics>,
    // Each site's answer is in, lyrics or none, so it isn't asked again;
    // `other_sites` keeps lrc.red's only where searched as lrc.red would.
    pub asked_lrc_red: bool,
    /// KuGou cleanly answered none; its LRC, had it sent some, could still be bettered by KRC.
    pub asked_kugou_miss: bool,
    pub asked_lrclib: bool,
    /// Every site answered, or enough to settle the choice, rather than the
    /// answer failing or stalling short of it.
    pub answered: bool,
    /// Stopped on word timing, unchecked, before the sites below it answered.
    pub settled: bool,
    /// Short provider keys from `PROVIDERS` that returned lyrics.
    pub providers: Vec<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct HubKey {
    video_id: String,
    title: String,
    artist: String,
    duration: Option<u32>,
    ignoring: Vec<Source>,
}

impl HubKey {
    fn new(track: &Track, ignoring: &HashSet<Source>) -> Self {
        let mut sorted: Vec<Source> = ignoring.iter().copied().collect();
        sorted.sort_unstable();
        Self {
            video_id: track.id.clone(),
            title: track.title.clone(),
            artist: track.artist_names(),
            duration: track.duration,
            ignoring: sorted,
        }
    }
}

/// Only complete or settled answers are kept; stalls are asked again.
fn answered(found: &Option<Found>) -> bool {
    found.as_ref().is_some_and(|f| f.answered)
}

static HUB_CACHE: LazyLock<SiteCache<HubKey, Option<Found>>> =
    LazyLock::new(|| SiteCache::new(answered));

pub(super) fn trim_cache() {
    HUB_CACHE.trim();
}

/// `None` without a pass, which only a check the UI starts renews, or when the
/// hub fails. Read as events arrive until `Answer::settled`, so a stall keeps what came.
pub(crate) async fn lyrics(track: &Track, ignoring: &HashSet<Source>) -> Option<Found> {
    // Cloned only on a miss.
    let fetch = || {
        let (track, ignoring) = (track.clone(), ignoring.clone());
        async move { lyrics_uncached(&track, &ignoring).await }
    };
    HUB_CACHE
        .get_or_fetch(HubKey::new(track, ignoring), fetch)
        .await
        .flatten()
}

async fn lyrics_uncached(track: &Track, ignoring: &HashSet<Source>) -> Option<Found> {
    let jwt = HUB.within(PASS_WAIT, false).await?;
    let artist = track.artist_names();
    let duration = track.duration.map(|d| d.to_string());
    let mut form = vec![
        ("videoId", track.id.as_str()),
        ("song", &track.title),
        ("artist", &artist),
        ("token", &jwt),
    ];
    form.extend(duration.as_deref().map(|d| ("duration", d)));
    let deadline = tokio::time::Instant::now() + DEADLINE;
    let request = crate::http::lyrics_client().post(LYRICS_URL).form(&form);
    let send = crate::http::send_unless_busy(request);
    let mut response = tokio::time::timeout_at(deadline, send)
        .await
        .ok()?
        .map_err(|e| log::debug!("lyrics hub: {e}"))
        .ok()?;
    if response.status() == reqwest::StatusCode::FORBIDDEN {
        refused(&jwt);
        return None;
    }
    let mut answer = Answer::new(ignoring);
    let (mut buffer, mut total, mut ended) = (Vec::new(), 0, false);
    while !answer.settled() && total <= sites::MAX_BODY {
        match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                total += chunk.len();
                answer.feed(&mut buffer, &chunk);
            }
            Ok(Ok(None)) => {
                ended = true;
                break;
            }
            _ => break,
        }
    }
    // The last event may end without its blank line.
    answer.read(&String::from_utf8_lossy(&buffer));
    Some(answer.found(ended))
}

#[derive(Deserialize)]
struct Event<'a> {
    #[serde(borrow)]
    provider: Cow<'a, str>,
    #[serde(borrow, default)]
    results: Option<&'a RawValue>,
}

#[derive(Default, Deserialize)]
struct EventResults {
    lyrics: Option<String>,
    synced: Option<String>,
    plain: Option<String>,
}

/// Providers in the order their lyrics are preferred, Apple Music's kind first.
const PROVIDERS: [(&str, Source); 6] = [
    ("golyrics", Source::BetterLyrics),
    ("spicy", Source::SpicyLyrics),
    ("binimum", Source::LrcRed),
    ("qq", Source::QqMusic),
    ("kugou", Source::KuGou),
    ("lrclib", Source::Lrclib),
];

#[derive(Default)]
struct Answer {
    slots: [Option<Lyrics>; PROVIDERS.len()],
    heard: [bool; PROVIDERS.len()],
    /// Sites reported wrong, counted as heard with none so later ones still wait.
    ignored: [bool; PROVIDERS.len()],
    /// KuGou sent well-formed `results` holding no lyrics.
    kugou_miss: bool,
}

impl Answer {
    fn new(ignoring: &HashSet<Source>) -> Self {
        let ignored = std::array::from_fn(|i| ignoring.contains(&PROVIDERS[i].1));
        Self {
            ignored,
            ..Self::default()
        }
    }
    /// Word timing came from a site every non-ignored one ranked above answered without.
    /// Unchecked yet, so timing that disagrees costs the sites after it.
    fn settled(&self) -> bool {
        for ((slot, &heard), &ignored) in self.slots.iter().zip(&self.heard).zip(&self.ignored) {
            if !heard && !ignored {
                return false;
            }
            if slot.as_ref().is_some_and(Lyrics::is_word_synced) {
                return true;
            }
        }
        false
    }

    /// Reads the events `chunk` completes, keeping an unfinished one in `buffer`.
    fn feed(&mut self, buffer: &mut Vec<u8>, chunk: &[u8]) {
        // The blank line ending an event may straddle the chunks.
        let mut scanned = buffer.len().saturating_sub(1);
        if !chunk.contains(&b'\r') {
            buffer.extend_from_slice(chunk);
        } else {
            buffer.extend(chunk.iter().copied().filter(|&b| b != b'\r'));
        }
        let mut start = 0;
        while let Some(at) = buffer[scanned..].windows(2).position(|w| w == b"\n\n") {
            let end = scanned + at;
            self.read(&String::from_utf8_lossy(&buffer[start..end]));
            (start, scanned) = (end + 2, end + 2);
        }
        // Once per chunk, so the rest isn't shifted down for every event.
        buffer.drain(..start);
    }

    /// An event's `data:` lines of `{"provider": …, "results": {…}}`.
    fn read(&mut self, event: &str) {
        // JSON skips the space after `data:`. One line, the usual, is borrowed.
        let mut data = event.lines().filter_map(|line| line.strip_prefix("data:"));
        let Some(first) = data.next() else {
            return;
        };
        let data: Cow<str> = match data.next() {
            None => first.into(),
            Some(second) => [first, second].into_iter().chain(data).collect(),
        };
        let Ok(event) = serde_json::from_str::<Event>(&data) else {
            return;
        };
        let Some(slot) = PROVIDERS.iter().position(|&(p, _)| p == event.provider) else {
            return;
        };
        self.heard[slot] = true;
        if self.ignored[slot] {
            return;
        }
        // Read apart, so an odd `results` is heard with no lyrics; none clears the slot.
        let results: Option<EventResults> =
            (event.results).and_then(|raw| serde_json::from_str(raw.get()).ok());
        if PROVIDERS[slot].1 == Source::KuGou {
            // Only a clean empty answer vouches that asking KuGou directly finds nothing either.
            self.kugou_miss = (results.as_ref())
                .is_some_and(|r| r.lyrics.as_deref().is_none_or(|t| t.trim().is_empty()));
        }
        let results = results.unwrap_or_default();
        self.slots[slot] = match PROVIDERS[slot].0 {
            "golyrics" => results
                .lyrics
                .as_deref()
                .and_then(|t| formats::ttml(&unwrap_ttml(t), Source::BetterLyrics.label())),
            "spicy" => results
                .lyrics
                .as_deref()
                .and_then(|t| formats::ttml(t, Source::SpicyLyrics.label())),
            "binimum" => results
                .lyrics
                .as_deref()
                .and_then(|t| formats::ttml(t, sites::LRC_RED)),
            // QRC, bare or in QQ Music's XML.
            "qq" => results.lyrics.as_deref().and_then(|t| {
                let t = unwrap_lyrics(t);
                formats::qrc(
                    &formats::qrc_content(&t).map_or(t, Cow::Owned),
                    Source::QqMusic.label(),
                )
            }),
            "kugou" => results
                .lyrics
                .as_deref()
                .and_then(|t| formats::lrc(&unwrap_lyrics(t), sites::KUGOU)),
            _ => sites::lrclib_lyrics(results.synced.as_deref(), results.plain.as_deref()),
        };
    }

    /// What came, answered once settled or `ended` with any site's answer,
    /// where a failure, a stall or a page not the hub's (busy) left sites unheard.
    fn found(self, ended: bool) -> Found {
        let settled = self.settled();
        let answered = settled || ended && self.heard.contains(&true);
        let providers = PROVIDERS
            .iter()
            .zip(&self.slots)
            .filter_map(|(&(key, _), slot)| slot.as_ref().map(|_| key))
            .collect();
        let unheard_active = self
            .heard
            .iter()
            .zip(&self.ignored)
            .any(|(&heard, &ignored)| !heard && !ignored);
        let [golyrics, spicy, binimum, qq, kugou, lrclib] = self.slots;
        let [_, _, asked_lrc_red, _, _, asked_lrclib] = self.heard;
        Found {
            apple: [golyrics, spicy, binimum].into_iter().flatten().collect(),
            others: [qq, kugou, lrclib].into_iter().flatten().collect(),
            asked_lrc_red,
            asked_kugou_miss: self.kugou_miss,
            asked_lrclib,
            answered,
            settled: settled && !ended && unheard_active,
            providers,
        }
    }
}

#[derive(Deserialize)]
struct TtmlEnvelope {
    ttml: Option<String>,
}

#[derive(Deserialize)]
struct LyricsEnvelope {
    lyrics: Option<String>,
}

/// Some sites' lyrics come as JSON holding them under `ttml`.
fn unwrap_ttml(text: &str) -> Cow<'_, str> {
    if text.starts_with('{')
        && let Ok(TtmlEnvelope { ttml: Some(inner) }) = serde_json::from_str(text)
    {
        return Cow::Owned(inner);
    }
    Cow::Borrowed(text)
}

/// Some sites' lyrics come as JSON holding them under `lyrics`.
fn unwrap_lyrics(text: &str) -> Cow<'_, str> {
    if text.starts_with('{')
        && let Ok(LyricsEnvelope {
            lyrics: Some(inner),
        }) = serde_json::from_str(text)
    {
        return Cow::Owned(inner);
    }
    Cow::Borrowed(text)
}

/// The hub's pass: a JWT good for a day from one address. `None` unless it
/// says when it was issued and when it lapses.
fn read_pass(jwt: String) -> Option<Pass> {
    #[derive(Deserialize)]
    struct Claims {
        iat: f64,
        exp: f64,
    }
    let mut parts = jwt.split('.');
    let claims = parts.nth(1)?.trim_end_matches('=');
    if parts.count() != 1 {
        return None;
    }
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims)
        .ok()?;
    let Claims { iat, exp } = serde_json::from_slice(&claims).ok()?;
    (iat >= 0.0 && exp > iat).then_some(Pass {
        token: jwt,
        issued: iat as u64,
        expiry: exp as u64,
    })
}

static HUB: LazyLock<SitePass> = LazyLock::new(|| {
    let rules = Rules {
        host: HOST,
        renewal_limit: RENEWAL_LIMIT,
        renew_within: None,
        check_gap: Duration::ZERO,
        counts_refusals: false,
    };
    let saved = crate::platform::secret::read(&pass_path()).and_then(read_pass);
    SitePass::new(rules, saved)
});

fn pass_path() -> std::path::PathBuf {
    crate::settings::data_dir().join("lyrics-pass.bin")
}

/// The hub's pass, for the UI to run Cloudflare's check for.
pub fn pass() -> &'static SitePass {
    &HUB
}

/// Whether songs are asked of the hub, so their lyrics are the best found.
pub fn has_pass() -> bool {
    HUB.has_pass()
}

/// A usable pass, starting a check if due and waiting up to `limit` for it.
pub async fn pass_within(limit: Duration) -> Option<String> {
    HUB.within(limit, true).await
}

/// Whether a song fetched from `start` went without the hub while a pass was
/// renewing, so its lyrics aren't kept.
pub fn missed_since(start: Instant) -> bool {
    HUB.missed_since(start)
}

/// Trades the check's token for a pass, kept for the next start: whether songs
/// went without the hub until now. Backs off when it gives none.
pub async fn verify(token: String) -> bool {
    let went_without = exchange(token).await;
    if went_without.is_none() {
        log::info!("the lyrics hub gave no pass");
        HUB.check_failed(Miss::Refused);
    }
    went_without.unwrap_or_default()
}

async fn exchange(token: String) -> Option<bool> {
    let request = crate::http::lyrics_client()
        .post(VERIFY_URL)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::json!({ "token": token }).to_string());
    let response = crate::http::send_unless_busy(request)
        .await
        .map_err(|e| log::debug!("lyrics hub pass: {e}"))
        .ok()?;
    #[derive(Deserialize)]
    struct VerifyAnswer {
        jwt: Option<String>,
    }
    let answer: VerifyAnswer = serde_json::from_slice(&sites::read(response).await?).ok()?;
    let pass = read_pass(answer.jwt?)?;
    if let Err(e) = crate::platform::secret::write(&pass_path(), &pass.token) {
        log::warn!("could not save the lyrics pass: {e}");
    }
    Some(HUB.store(pass))
}

/// The hub refused `jwt`, as it does once the address changes.
fn refused(jwt: &str) {
    if HUB.refused(jwt) {
        let _ = std::fs::remove_file(pass_path());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use serde_json::Value;
    use tokio::sync::Notify;

    use super::*;

    fn event(provider: &str, results: Value) -> String {
        format!(
            "event: provider\ndata: {}\n\n",
            serde_json::json!({ "provider": provider, "results": results })
        )
    }

    #[test]
    fn reads_each_sites_lyrics_best_first() {
        let stream = [
            "event: metadata\r\ndata: {\"song\":\"Dummy Song\"}\r\n\r\n".to_owned(),
            event(
                "lrclib",
                serde_json::json!({ "synced": "[00:01.00]Alpha", "plain": "Alpha" }),
            ),
            event(
                "qq",
                serde_json::json!({ "lyrics": serde_json::json!({ "lyrics": QRC }).to_string() }),
            ),
            event(
                "binimum",
                serde_json::json!({ "lyrics": LINE_TIMED, "timingType": "line" }),
            ),
            event(
                "golyrics",
                serde_json::json!({ "lyrics": serde_json::json!({ "ttml": LINE_TIMED }).to_string() }),
            ),
            // Split over two `data:` lines, which join.
            event(
                "kugou",
                serde_json::json!({ "lyrics": r#"{"lyrics":"[00:01.00]Alpha"}"# }),
            )
            .replacen(r#","results""#, "\ndata: ,\"results\"", 1),
            event("someday", serde_json::json!({ "lyrics": "Alpha" })),
            "data: [DONE]\n\n".to_owned(),
        ]
        .concat();
        assert!(stream.contains("\ndata: ,\"results\""));
        // In chunks that split lines and blank lines.
        let read_all = |stream: &str| {
            let (mut answer, mut buffer) = (Answer::default(), Vec::new());
            for chunk in stream.as_bytes().chunks(7) {
                answer.feed(&mut buffer, chunk);
            }
            answer.read(&String::from_utf8_lossy(&buffer));
            answer.found(false)
        };
        let found = read_all(&stream);
        assert_eq!(
            sources(&found.apple),
            ["Source: Better Lyrics", "Source: lrc.red"]
        );
        assert_eq!(
            sources(&found.others),
            ["Source: QQ Music", "Source: KuGou", "Source: LRCLIB"]
        );
        assert!(found.others[0].is_word_synced());
        assert!(
            found
                .apple
                .iter()
                .chain(&found.others)
                .all(|l| l.lines == ["Alpha"] && l.starts == [1.0])
        );
        assert!(found.asked_lrc_red && found.asked_lrclib);
        assert!(!found.asked_kugou_miss, "KuGou's LRC may still be bettered");
        let kugou_miss = |results| read_all(&event("kugou", results)).asked_kugou_miss;
        assert!(kugou_miss(serde_json::json!({})), "a clean miss");
        assert!(!kugou_miss(Value::Null), "no results isn't one");
        assert!(!kugou_miss(serde_json::json!("odd")), "nor are odd ones");
        assert_eq!(read_all("<html>busy</html>"), Found::default());
    }

    #[test]
    fn answered_once_settled_or_ended_with_an_answer() {
        let lrclib = event("lrclib", serde_json::json!({ "plain": "Alpha" }));
        let golyrics = event(
            "golyrics",
            serde_json::json!({ "lyrics": serde_json::json!({ "ttml": WORD_TIMED }).to_string() }),
        );
        let found = |events: &[&str], ended| {
            let mut answer = Answer::default();
            events.iter().for_each(|e| answer.read(e));
            let found = answer.found(ended);
            (found.answered, found.settled)
        };
        assert_eq!(found(&[], true), (false, false), "a page not the hub's");
        assert_eq!(found(&[&lrclib], true), (true, false), "a site left out");
        assert_eq!(found(&[&lrclib], false), (false, false), "cut short");
        assert_eq!(found(&[&lrclib, &golyrics], false), (true, true));
        assert_eq!(
            found(&[&lrclib, &golyrics], true),
            (true, false),
            "every site had its say"
        );
    }

    const LINE_TIMED: &str = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="1.0" end="2.0">Alpha</p></div></body></tt>"#;
    const WORD_TIMED: &str = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="1.0" end="2.0"><span begin="1.0" end="1.5">Al</span><span begin="1.5" end="2.0">pha</span></p></div></body></tt>"#;
    const QRC: &str =
        r#"<QrcInfos><Lyric_1 LyricContent="[1000,1000]Alpha(1000,1000)"/></QrcInfos>"#;

    fn sources(list: &[Lyrics]) -> Vec<&str> {
        list.iter().map(|l| l.source.as_str()).collect()
    }

    #[test]
    fn settles_on_word_timing_once_every_site_above_has_answered() {
        assert!(formats::ttml(WORD_TIMED, "").is_some_and(|l| l.is_word_synced()));
        let (mut answer, mut buffer) = (Answer::default(), Vec::new());
        let events = [
            event("binimum", serde_json::json!({ "lyrics": LINE_TIMED })),
            event("golyrics", serde_json::json!({})),
            event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })),
        ];
        for (i, event) in events.iter().enumerate() {
            assert!(!answer.settled(), "settled before event {i}");
            answer.feed(&mut buffer, event.replace('\n', "\r\n").as_bytes());
        }
        assert!(answer.settled());
        // A half-sent event, as a stall leaves, adds nothing to what came.
        answer.feed(&mut buffer, b"data: {\"provi");
        answer.read(&String::from_utf8_lossy(&buffer));
        let found = answer.found(false);
        assert_eq!(
            sources(&found.apple),
            ["Source: Spicy Lyrics", "Source: lrc.red"]
        );
        assert!(found.asked_lrc_red && !found.asked_lrclib);
    }

    #[test]
    fn an_odd_answer_is_heard_with_none_and_null_clears_the_slot() {
        let mut answer = Answer::default();
        answer.read(&event("binimum", serde_json::json!({ "lyrics": 5 })));
        assert!(answer.heard[2] && answer.slots[2].is_none());
        answer.read(&event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })));
        assert!(answer.slots[1].is_some());
        answer.read(&event("spicy", Value::Null));
        assert!(answer.slots[1].is_none());
    }

    #[test]
    fn reads_on_while_a_better_site_may_answer() {
        let golyrics = serde_json::json!({ "ttml": WORD_TIMED }).to_string();
        let (mut answer, mut buffer) = (Answer::default(), Vec::new());
        answer.feed(
            &mut buffer,
            event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })).as_bytes(),
        );
        assert!(!answer.settled(), "Apple Music's may still come");
        answer.feed(
            &mut buffer,
            event("golyrics", serde_json::json!({ "lyrics": golyrics })).as_bytes(),
        );
        assert!(answer.settled());
        assert_eq!(
            sources(&answer.found(false).apple),
            ["Source: Better Lyrics", "Source: Spicy Lyrics"]
        );
    }

    #[test]
    fn settles_on_other_sites_word_timing_once_apple_musics_kind_has_none() {
        let (mut answer, mut buffer) = (Answer::default(), Vec::new());
        let qq = serde_json::json!({ "lyrics": QRC });
        answer.feed(&mut buffer, event("qq", qq).as_bytes());
        for provider in ["golyrics", "spicy"] {
            answer.feed(
                &mut buffer,
                event(provider, serde_json::json!({})).as_bytes(),
            );
            assert!(!answer.settled(), "a site ranked above QQ may still come");
        }
        let binimum = serde_json::json!({ "lyrics": LINE_TIMED });
        answer.feed(&mut buffer, event("binimum", binimum).as_bytes());
        assert!(answer.settled(), "KuGou's and LRCLIB's rank below QQ's");
    }

    #[test]
    fn a_site_reported_wrong_does_not_settle_the_stream() {
        let ignoring = HashSet::from([Source::BetterLyrics]);
        let (mut answer, mut buffer) = (Answer::new(&ignoring), Vec::new());
        let golyrics = serde_json::json!({ "ttml": WORD_TIMED }).to_string();
        answer.feed(
            &mut buffer,
            event("golyrics", serde_json::json!({ "lyrics": golyrics })).as_bytes(),
        );
        assert!(!answer.settled(), "ignored site drops its lyrics");
        answer.feed(
            &mut buffer,
            event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })).as_bytes(),
        );
        assert!(
            answer.settled(),
            "golyrics still counted as heard, so spicy settles"
        );
        let found = answer.found(false);
        assert_eq!(sources(&found.apple), ["Source: Spicy Lyrics"]);
        assert_eq!(found.providers, ["spicy"]);

        // An ignored higher-ranked site that never answers must not stall `settled()`.
        let (mut answer, mut buffer) = (Answer::new(&ignoring), Vec::new());
        answer.feed(
            &mut buffer,
            event("spicy", serde_json::json!({ "lyrics": WORD_TIMED })).as_bytes(),
        );
        assert!(
            answer.settled(),
            "spicy settles immediately without waiting on ignored golyrics"
        );
        let found = answer.found(false);
        assert!(found.answered);
        assert_eq!(found.providers, ["spicy"]);
    }

    #[test]
    fn reads_when_a_pass_was_issued_and_lapses() {
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"iat":1795411254,"exp":1795497654,"ip":"192.0.2.1"}"#);
        let pass = read_pass(format!("header.{claims}.signature")).unwrap();
        assert_eq!(pass.issued, 1_795_411_254);
        assert_eq!(pass.expiry, 1_795_497_654);
        assert_eq!(read_pass("not a token".into()), None);
        assert_eq!(read_pass("a.e30.c".into()), None, "no times");
    }

    #[tokio::test]
    async fn hub_cache_coalesces_and_caches_only_answered_results() {
        assert_eq!(DEADLINE, Duration::from_secs(8));
        let cache = Arc::new(SiteCache::new(answered));
        let calls = Arc::new(AtomicUsize::new(0));
        let track = Track {
            id: "vid1".into(),
            title: "Song".into(),
            duration: Some(200),
            ..Track::default()
        };
        let key = HubKey::new(&track, &HashSet::from([Source::Lrclib]));

        // Stalled (unanswered) responses are returned but not cached.
        let stalled = Found {
            answered: false,
            ..Found::default()
        };
        let c = Arc::clone(&calls);
        let s = stalled.clone();
        let res = cache
            .get_or_fetch(key.clone(), move || async move {
                c.fetch_add(1, Ordering::Relaxed);
                Some(s)
            })
            .await;
        assert_eq!(res, Some(Some(stalled)));
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Concurrent callers share one answered fetch and cache the result.
        let answered = Found {
            answered: true,
            asked_lrclib: true,
            ..Found::default()
        };
        let gate = Arc::new(Notify::new());
        let (a_cache, b_cache) = (Arc::clone(&cache), Arc::clone(&cache));
        let (a_calls, b_calls) = (Arc::clone(&calls), Arc::clone(&calls));
        let (a_gate, b_gate) = (Arc::clone(&gate), Arc::clone(&gate));
        let (a_ans, b_ans) = (answered.clone(), answered.clone());
        let (a_key, b_key) = (key.clone(), key.clone());
        let t1 = tokio::spawn(async move {
            a_cache
                .get_or_fetch(a_key, move || async move {
                    a_calls.fetch_add(1, Ordering::Relaxed);
                    a_gate.notified().await;
                    Some(a_ans)
                })
                .await
        });
        tokio::task::yield_now().await;
        let t2 = tokio::spawn(async move {
            b_cache
                .get_or_fetch(b_key, move || async move {
                    b_calls.fetch_add(1, Ordering::Relaxed);
                    b_gate.notified().await;
                    Some(b_ans)
                })
                .await
        });
        tokio::task::yield_now().await;
        gate.notify_waiters();
        assert_eq!(t1.await.unwrap(), Some(Some(answered.clone())));
        assert_eq!(t2.await.unwrap(), Some(Some(answered.clone())));
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // Later lookups hit the cache without running the fetcher, an idle trim keeping fresh answers.
        cache.trim();
        let cached = cache
            .get_or_fetch(key, || async {
                panic!("should hit cache");
            })
            .await;
        assert_eq!(cached, Some(Some(answered)));
    }
}
