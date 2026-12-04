//! YouTube's lyrics, or another site's better ones that agree with them:
//! word timing first, then timed lines, as the iOS app picks them.

mod formats;
pub mod hub;
pub(crate) mod matching;
mod sites;
pub mod translate;
mod youtube;

use std::{borrow::Borrow, cell::Cell, ops::Range, time::Duration};

use serde::{Deserialize, Serialize};

pub(super) use youtube::timed;

use super::Track;

/// Kept beside a download as JSON.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Lyrics {
    pub lines: Vec<String>,
    /// Each line's start in seconds when synced, else empty.
    pub starts: Vec<f64>,
    /// Each line's end where every line has one, else empty.
    pub ends: Vec<f64>,
    /// Each line's words when sung word by word, else empty; a line may still
    /// have none.
    pub words: Vec<Vec<Word>>,
    /// Each line's translation, `""` where it has none; empty without any.
    pub translations: Vec<String>,
    /// Each line in Latin letters, likewise.
    pub romanised: Vec<String>,
    /// A duet's second singer's lines, by index, drawn on the right.
    pub trailing: Vec<usize>,
    /// Each line's background vocals, sung apart from its words, `""` where
    /// it has none; empty without any.
    pub background: Vec<String>,
    /// Their words, likewise.
    pub background_words: Vec<Vec<Word>>,
    /// Where they come from, such as "Source: Musixmatch".
    pub source: String,
}

/// A word or syllable as sung, its text keeping any space after it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Word {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

/// A blank or "♪" line, a break between sung ones.
pub fn is_break(line: &str) -> bool {
    !line.chars().any(char::is_alphanumeric)
}

impl Lyrics {
    /// Keeps the blank lines between verses.
    pub fn plain(body: &str, source: String) -> Self {
        Self {
            lines: body.lines().map(str::to_owned).collect(),
            source,
            ..Self::default()
        }
    }

    pub fn is_synced(&self) -> bool {
        !self.starts.is_empty() && self.starts.len() == self.lines.len()
    }

    pub fn is_word_synced(&self) -> bool {
        self.is_synced() && self.words.len() == self.lines.len()
    }

    /// Within the lines and words any site's may have, as the panel builds
    /// them all.
    pub fn within_limits(&self) -> bool {
        let words = self.words.iter().chain(&self.background_words);
        self.lines.len() <= formats::MAX_LINES
            && words.map(Vec::len).sum::<usize>() <= formats::MAX_WORDS
    }

    /// Line `i`'s background vocals' words, sung in time with its own.
    pub fn background_words(&self, i: usize) -> &[Word] {
        match self.background_words.get(i) {
            Some(words) if self.is_synced() => words,
            _ => &[],
        }
    }

    /// Sung spans, sorted and merged: word timing where present, else each
    /// line to its end, at most `LINE_SECS` and never past the next; `None`
    /// if untimed.
    pub fn sung(&self) -> Option<Vec<Range<f64>>> {
        if !self.is_synced() {
            return None;
        }
        let ends = (self.ends.len() == self.lines.len()).then_some(&self.ends);
        let mut spans = Vec::new();
        for (i, (line, &start)) in self.lines.iter().zip(&self.starts).enumerate() {
            // Background vocals are sung too, so no blend cuts them.
            spans.extend(self.background_words(i).iter().map(|w| w.start..w.end));
            match self.words.get(i).filter(|w| !w.is_empty()) {
                Some(words) => spans.extend(words.iter().map(|w| w.start..w.end)),
                // A blank or "♪" line is a break, which still ends the one before.
                None if !is_break(line) => {
                    let next = self.starts.get(i + 1).copied().unwrap_or(f64::INFINITY);
                    // YouTube's ends often run on to the next line, across a break.
                    let end = ends
                        .map(|ends| ends[i])
                        .filter(|&end| end > start)
                        .unwrap_or(f64::INFINITY)
                        .min(start + LINE_SECS)
                        .min(next);
                    spans.push(start..end);
                }
                None => {}
            }
        }
        spans.retain(|s| s.start.is_finite() && s.end.is_finite() && s.start < s.end);
        spans.sort_unstable_by(|a, b| a.start.total_cmp(&b.start));
        spans.dedup_by(|later, kept| {
            let joins = later.start - kept.end < SUNG_GAP_SECS;
            if joins {
                kept.end = kept.end.max(later.end);
            }
            joins
        });
        (!spans.is_empty()).then_some(spans)
    }
}

/// Where lyrics come from, in the order the panel offers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    YouTube,
    BetterLyrics,
    SpicyLyrics,
    LrcRed,
    QqMusic,
    KuGou,
    Lrclib,
}

impl Source {
    const SITES: [Self; 6] = [
        Self::BetterLyrics,
        Self::SpicyLyrics,
        Self::LrcRed,
        Self::QqMusic,
        Self::KuGou,
        Self::Lrclib,
    ];

    /// By the label the sites' lyrics are given; YouTube's name the lyrics'
    /// own provider, such as Musixmatch.
    pub fn of(lyrics: &Lyrics) -> Self {
        Self::SITES
            .into_iter()
            .find(|site| lyrics.source == site.label())
            .unwrap_or(Self::YouTube)
    }

    /// The label its lyrics are given.
    const fn label(self) -> &'static str {
        match self {
            Self::YouTube => "Source: YouTube",
            Self::BetterLyrics => "Source: Better Lyrics",
            Self::SpicyLyrics => "Source: Spicy Lyrics",
            Self::LrcRed => "Source: lrc.red",
            Self::QqMusic => "Source: QQ Music",
            Self::KuGou => "Source: KuGou",
            Self::Lrclib => "Source: LRCLIB",
        }
    }

    pub fn name(self) -> &'static str {
        &self.label()["Source: ".len()..]
    }
}

/// `source`'s lyrics among those `find` gave, else its own choice, the first.
pub fn picked<L: Borrow<Lyrics>>(found: &[L], source: Option<Source>) -> Option<&L> {
    source
        .and_then(|source| found.iter().find(|l| Source::of(L::borrow(l)) == source))
        .or(found.first())
}

/// How long a line counts as sung at most, in seconds.
const LINE_SECS: f64 = 5.0;
/// Sung spans closer than this are one, as a breath isn't a gap.
const SUNG_GAP_SECS: f64 = 0.6;

/// A song's lyrics as `find` found them.
#[derive(Debug, Default)]
pub struct Found {
    /// YouTube's, or another site's that agree with them, first, then the
    /// rest that agree, one per source.
    pub lyrics: Vec<Lyrics>,
    /// No source that could change the choice went unasked, as the hub
    /// answered.
    pub whole: bool,
}

/// Only YouTube's failure fails, so the song is asked again rather than shown
/// unchecked.
pub(super) async fn find(
    track: &Track,
    own: impl Future<Output = super::Result<Option<Lyrics>>>,
) -> super::Result<Found> {
    // A music video's timing is its own, which other sites' songs needn't share.
    if track.video {
        return own.await.map(|own| Found {
            lyrics: Vec::from_iter(own),
            whole: true,
        });
    }
    let sites = async { Ok::<_, String>(other_sites(track).await) };
    let (own, (found, early_lrc_red)) = tokio::try_join!(own, sites)?;
    let reference = own.as_ref().map(matching::Reference::new);
    let agree = |lyrics: &Lyrics| checked(lyrics, reference.as_ref());
    // The hub stopped on the first word timing, so the sites below it stand
    // unheard unless it agrees.
    let settled = !found.settled
        || (found.apple.iter().chain(&found.others))
            .find(|l| l.is_word_synced())
            .is_some_and(agree);
    let whole = found.answered && settled && early_lrc_red.is_some();
    let apple = found.apple.into_iter().chain(early_lrc_red.flatten());
    let mut apple: Vec<_> = apple.filter(agree).collect();
    let mut others: Vec<_> = found.others.into_iter().filter(agree).collect();
    let mut agreed = apple.iter().chain(&others);
    // KuGou is slow and often has another version, so it's asked only for word
    // timing the rest lack, where YouTube's lyrics can vouch for it.
    let wants_words = own.is_some() && !agreed.clone().any(Lyrics::is_word_synced);
    // LRCLIB only for timing YouTube's lyrics lack, unless the hub asked it.
    let wants_lines = !own.as_ref().is_some_and(Lyrics::is_synced)
        && !found.asked_lrclib
        && !agreed.any(Lyrics::is_synced);
    // The hub may have stopped on disagreeing word timing before lrc.red answered.
    let wants_lrc_red = wants_words && !found.asked_lrc_red;
    let (kugou, lrclib, lrc_red) = tokio::join!(
        within(wants_words, Duration::from_secs(4), sites::kugou(track)),
        within(wants_lines, Duration::from_secs(7), sites::lrclib(track)),
        within(wants_lrc_red, LRC_RED_WITHIN, sites::lrc_red(track)),
    );
    let whole = whole && kugou.is_some() && lrclib.is_some() && lrc_red.is_some();
    let (kugou, lrclib) = (kugou.flatten(), lrclib.flatten());
    others.extend([kugou, lrclib].into_iter().flatten().filter(agree));
    apple.extend(lrc_red.flatten().filter(agree));
    Ok(Found {
        lyrics: chosen(own, apple, others),
        whole,
    })
}

/// lrc.red can take three requests in turn.
const LRC_RED_WITHIN: Duration = Duration::from_secs(6);

/// The hub's lyrics, and lrc.red's where the hub lacks Apple Music word timing
/// (as `within` gives it); both run alongside YouTube's.
async fn other_sites(track: &Track) -> (hub::Found, Option<Option<Lyrics>>) {
    let mut found = hub::lyrics(track).await.unwrap_or_default();
    let asks = asks_lrc_red_now(&mut found, track);
    found.asked_lrc_red |= asks;
    let lrc_red = within(asks, LRC_RED_WITHIN, sites::lrc_red(track)).await;
    (found, lrc_red)
}

/// Keeps `asked_lrc_red` only where binimum, lrc.red, searched as lrc.red
/// would; asks it now only without Apple Music word timing.
fn asks_lrc_red_now(found: &mut hub::Found, track: &Track) -> bool {
    found.asked_lrc_red = found.asked_lrc_red && sites::lrc_red_searches_as_given(track);
    !found.asked_lrc_red && !found.apple.iter().any(Lyrics::is_word_synced)
}

/// `fetch`'s answer, nothing unless `wanted`; `None` for a timeout, or for
/// nothing found past a failed request (held included).
async fn within<T>(
    wanted: bool,
    deadline: Duration,
    fetch: impl Future<Output = Option<T>>,
) -> Option<Option<T>> {
    if !wanted {
        return Some(None);
    }
    let fetch = sites::FAILED.scope(Cell::new(false), async {
        let found = fetch.await;
        (found, sites::FAILED.with(Cell::get))
    });
    let (found, failed) = tokio::time::timeout(deadline, fetch).await.ok()?;
    (found.is_some() || !failed).then_some(found)
}

/// Another site's lyrics agree with YouTube's, always the recording playing,
/// in mostly the same words in time, or stand where YouTube has none.
fn checked(other: &Lyrics, own: Option<&matching::Reference>) -> bool {
    other.within_limits() && own.is_none_or(|own| own.agrees(other))
}

/// Word timing, Apple Music's kind first; then timed lines, Apple Music's kind,
/// YouTube's, the others'; then YouTube's text, or any. Sites' come checked.
/// The choice leads the rest, each source's best once.
fn chosen(own: Option<Lyrics>, apple: Vec<Lyrics>, others: Vec<Lyrics>) -> Vec<Lyrics> {
    let split = apple.len();
    let mut sites = apple;
    sites.extend(others);
    let pick = sites.iter().position(Lyrics::is_word_synced).or_else(|| {
        let timed = |range: &[Lyrics]| range.iter().position(Lyrics::is_synced);
        timed(&sites[..split]).or_else(|| {
            if own.as_ref().is_some_and(Lyrics::is_synced) {
                None
            } else {
                timed(&sites[split..]).map(|i| split + i)
            }
        })
    });
    let first = match pick {
        Some(i) => Some(i),
        None if own.is_some() => None,
        // Any other site's before Apple Music's kind, which are untimed here.
        None if sites.len() > split => Some(split),
        None => (!sites.is_empty()).then_some(0),
    }
    .map(|i| sites.remove(i));
    // The choice is already its source's best, so is never replaced.
    let timing = |l: &Lyrics| (l.is_word_synced(), l.is_synced());
    let mut found: Vec<Lyrics> = Vec::new();
    for lyrics in first.into_iter().chain(own).chain(sites) {
        let source = Source::of(&lyrics);
        match found.iter_mut().find(|kept| Source::of(kept) == source) {
            Some(kept) if timing(&lyrics) > timing(kept) => *kept = lyrics,
            Some(_) => {}
            None => found.push(lyrics),
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lyrics(starts: &[f64], words: bool, source: &str) -> Lyrics {
        Lyrics {
            lines: vec!["Alpha".into(), "Beta".into()],
            starts: starts.to_vec(),
            words: if words {
                vec![
                    vec![Word {
                        text: "Alpha".into(),
                        start: 1.0,
                        end: 2.0,
                    }],
                    vec![Word {
                        text: "Beta".into(),
                        start: 3.0,
                        end: 4.0,
                    }],
                ]
            } else {
                Vec::new()
            },
            source: source.into(),
            ..Lyrics::default()
        }
    }

    fn timed_lines(lines: &[&str], starts: &[f64], words: Vec<Vec<Word>>) -> Lyrics {
        Lyrics {
            lines: lines.iter().map(|&l| l.into()).collect(),
            starts: starts.to_vec(),
            words,
            ..Lyrics::default()
        }
    }

    fn words(spans: &[(f64, f64)]) -> Vec<Word> {
        spans
            .iter()
            .map(|&(start, end)| Word {
                text: "la ".into(),
                start,
                end,
            })
            .collect()
    }

    #[test]
    fn sung_by_words_joins_those_a_breath_apart() {
        let lyrics = timed_lines(
            &["One", "Two", "Three"],
            &[1.0, 5.0, 20.0],
            vec![
                words(&[(1.0, 1.5), (1.9, 2.4), (3.1, 3.5)]),
                // Out of order, overlapping, and one ending before it starts.
                words(&[(6.0, 7.0), (5.0, 6.5), (9.0, 8.0)]),
                Vec::new(),
            ],
        );
        assert_eq!(
            lyrics.sung(),
            Some(vec![1.0..2.4, 3.1..3.5, 5.0..7.0, 20.0..25.0]),
            "a line without words is sung as a line"
        );
    }

    #[test]
    fn sung_by_lines_runs_to_the_next_at_most_a_while() {
        let lyrics = timed_lines(
            &["One", "♪", "Two", "Three"],
            &[0.0, 10.0, 12.0, 13.0],
            Vec::new(),
        );
        assert_eq!(lyrics.sung(), Some(vec![0.0..5.0, 12.0..18.0]));
    }

    #[test]
    fn sung_by_lines_ends_where_they_end() {
        let lyrics = Lyrics {
            // Shorter than the cap, longer, past the next line, and not after
            // its start.
            ends: vec![3.0, 11.0, 20.0, 40.0, 31.0, 34.0],
            ..timed_lines(
                &["One", "♪", "Two", "Three", "♪", "Four"],
                &[0.0, 10.0, 12.0, 22.0, 25.0, 35.0],
                Vec::new(),
            )
        };
        assert_eq!(
            lyrics.sung(),
            Some(vec![0.0..3.0, 12.0..17.0, 22.0..25.0, 35.0..40.0])
        );
    }

    #[test]
    fn sung_is_unknown_without_timing() {
        assert_eq!(Lyrics::plain("One\nTwo", String::new()).sung(), None);
        assert_eq!(Lyrics::default().sung(), None);
        assert_eq!(
            timed_lines(&["", "♪"], &[0.0, 4.0], Vec::new()).sung(),
            None
        );
    }

    #[test]
    fn chooses_other_sites_only_where_they_agree_with_youtube() {
        let youtube = lyrics(&[1.0, 3.0], false, "");
        let plain = lyrics(&[], false, "");
        let apple = lyrics(&[1.0, 3.0], true, "Source: lrc.red");
        let late = lyrics(&[5.0, 7.0], true, "Source: lrc.red");
        let other = Lyrics {
            lines: vec!["Gamma".into(), "Delta".into()],
            ..lyrics(&[1.0, 3.0], false, "Source: LRCLIB")
        };
        let community = lyrics(&[1.2, 3.2], false, "Source: LRCLIB");
        let lines = lyrics(&[1.1, 3.1], false, "Source: lrc.red");
        let kugou = lyrics(&[1.3, 3.3], true, "Source: KuGou");
        let pick = |own: &Lyrics, apple: &[&Lyrics], others: &[&Lyrics]| {
            let reference = matching::Reference::new(own);
            let keep = |list: &[&Lyrics]| {
                list.iter()
                    .filter(|l| checked(l, Some(&reference)))
                    .map(|&l| l.clone())
                    .collect()
            };
            chosen(Some(own.clone()), keep(apple), keep(others))
                .into_iter()
                .next()
        };
        assert_eq!(pick(&youtube, &[&apple], &[&kugou]), Some(apple.clone()));
        assert_eq!(
            pick(&youtube, &[&late], &[]),
            Some(youtube.clone()),
            "out of time"
        );
        assert_eq!(
            pick(&youtube, &[&plain], &[]),
            Some(youtube.clone()),
            "untimed never beats timed"
        );
        assert_eq!(
            pick(&youtube, &[&lines], &[&kugou]),
            Some(kugou.clone()),
            "words beat lines"
        );
        assert_eq!(pick(&youtube, &[&lines], &[]), Some(lines.clone()));
        assert_eq!(
            pick(&plain, &[], &[&kugou]),
            Some(kugou.clone()),
            "timing YouTube's words lack"
        );
        assert_eq!(
            pick(&plain, &[], &[&other]),
            Some(plain.clone()),
            "another song's"
        );
        assert_eq!(pick(&plain, &[], &[&community]), Some(community.clone()));
        assert_eq!(
            pick(&plain, &[], &[&plain]),
            Some(plain.clone()),
            "untimed adds nothing"
        );
        assert_eq!(
            chosen(None, vec![apple.clone()], vec![community.clone()]),
            [apple.clone(), community.clone()]
        );
        assert_eq!(
            chosen(None, Vec::new(), vec![plain.clone()]),
            std::slice::from_ref(&plain),
            "better than none"
        );
        assert_eq!(chosen(None, Vec::new(), Vec::new()), []);
        assert_eq!(
            chosen(
                Some(youtube.clone()),
                vec![lines.clone(), apple.clone()],
                vec![
                    lyrics(&[1.3, 3.3], false, "Source: KuGou"),
                    community.clone(),
                    kugou.clone()
                ]
            ),
            [apple, youtube, kugou, community],
            "the choice, then the rest, each source's best once"
        );
    }

    #[tokio::test]
    async fn a_site_timed_out_or_failing_goes_unanswered() {
        let soon = Duration::from_millis(1);
        let unwanted = within(false, soon, async { Some(1) }).await;
        assert_eq!(unwanted, Some(None));
        let found = within(true, soon, async { Some(1) }).await;
        assert_eq!(found, Some(Some(1)));
        let miss = within(true, soon, async { None::<u8> }).await;
        assert_eq!(miss, Some(None), "a miss is an answer");
        let slow = within(true, soon, std::future::pending::<Option<u8>>()).await;
        assert_eq!(slow, None);
        let fail = |found| async move {
            sites::FAILED.with(|failed| failed.set(true));
            found
        };
        assert_eq!(within(true, soon, fail(None::<u8>)).await, None);
        assert_eq!(within(true, soon, fail(Some(1))).await, Some(Some(1)));
        let both = tokio::join!(
            within(true, soon, fail(None::<u8>)),
            within(true, soon, async { None::<u8> })
        );
        assert_eq!(both, (None, Some(None)), "each site's failures its own");
    }

    #[test]
    fn lyrics_kept_as_json_read_back_whole() {
        let found = vec![
            lyrics(&[1.0, 3.0], true, sites::KUGOU),
            Lyrics {
                translations: vec!["Alfa".into(), String::new()],
                ..lyrics(&[], false, "")
            },
        ];
        let json = serde_json::to_string(&found).unwrap();
        assert_eq!(serde_json::from_str::<Vec<Lyrics>>(&json).unwrap(), found);
        assert_eq!(
            serde_json::from_str::<Lyrics>("{}").unwrap(),
            Lyrics::default()
        );
        let older = r#"{"lines":["Alpha"],"starts":[1.0],"ends":[],"words":[],"translations":[],"romanised":[],"source":"S"}"#;
        assert_eq!(
            serde_json::from_str::<Lyrics>(older).unwrap(),
            Lyrics {
                source: "S".into(),
                ..timed_lines(&["Alpha"], &[1.0], Vec::new())
            },
            "saved before duets"
        );
    }

    #[test]
    fn background_vocals_are_sung_too() {
        let lyrics = Lyrics {
            background_words: vec![words(&[(0.5, 0.9)]), Vec::new()],
            ..timed_lines(
                &["One", "Two"],
                &[1.0, 9.0],
                vec![words(&[(1.0, 2.0)]), Vec::new()],
            )
        };
        assert_eq!(lyrics.sung(), Some(vec![0.5..2.0, 9.0..14.0]));
    }

    #[test]
    fn picks_a_source_by_its_label_else_the_choice() {
        let found = [
            lyrics(&[], false, sites::KUGOU),
            lyrics(&[], false, "Source: Musixmatch"),
            lyrics(&[], false, sites::LRC_RED),
        ];
        let source = |found: Option<&Lyrics>| found.map(Source::of);
        assert_eq!(
            source(picked(&found, Some(Source::LrcRed))),
            Some(Source::LrcRed)
        );
        assert_eq!(
            source(picked(&found, Some(Source::YouTube))),
            Some(Source::YouTube)
        );
        assert_eq!(
            source(picked(&found, Some(Source::SpicyLyrics))),
            Some(Source::KuGou),
            "one not found"
        );
        assert_eq!(source(picked(&found, None)), Some(Source::KuGou));
        assert_eq!(picked::<Lyrics>(&[], None), None);
        for (label, source) in [
            ("Source: Better Lyrics", Source::BetterLyrics),
            ("Source: Spicy Lyrics", Source::SpicyLyrics),
            ("Source: QQ Music", Source::QqMusic),
            ("Source: LRCLIB", Source::Lrclib),
            ("", Source::YouTube),
        ] {
            assert_eq!(Source::of(&lyrics(&[], false, label)), source, "{label}");
        }
    }

    #[test]
    fn hubs_binimum_counts_as_lrc_red_only_where_searched_alike() {
        let track = |title: &str, artists: &[&str]| Track {
            title: title.into(),
            artists: artists
                .iter()
                .map(|&name| crate::api::ArtistRef {
                    id: None,
                    name: name.into(),
                })
                .collect(),
            ..Track::default()
        };
        let heard = || hub::Found {
            asked_lrc_red: true,
            ..hub::Found::default()
        };
        let ask = |mut found: hub::Found, track: &Track| {
            let now = asks_lrc_red_now(&mut found, track);
            (now, found.asked_lrc_red)
        };
        let plain = track("Alpha", &["Beta"]);
        assert_eq!(ask(heard(), &plain), (false, true));
        assert_eq!(
            ask(hub::Found::default(), &plain),
            (true, false),
            "lrc.red never answered"
        );
        for (title, artists, why) in [
            (
                "Alpha (feat. Gamma)",
                &["Beta"][..],
                "searched without the credit",
            ),
            ("Alpha", &["Beta", "Gamma"], "searched by the first artist"),
            ("晴天", &["周杰倫"], "searched again in Simplified"),
            ("Alpha", &["Beta - Topic"], "searched without \" - Topic\""),
        ] {
            assert_eq!(ask(heard(), &track(title, artists)), (true, false), "{why}");
        }
        assert_eq!(
            ask(heard(), &track("ハレ晴レ", &["周杰倫"])),
            (false, true),
            "kana, so not simplified"
        );
        // Word timing YouTube's may yet reject leaves lrc.red to `find`.
        let words = hub::Found {
            apple: vec![lyrics(&[1.0, 3.0], true, "Source: Better Lyrics")],
            ..heard()
        };
        assert_eq!(
            ask(words, &track("Alpha", &["Beta", "Gamma"])),
            (false, false)
        );
    }
}
