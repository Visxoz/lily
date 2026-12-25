//! A long playlist's pages, a few asked for ahead of the token that leads to each.
//! A page counts only once the one before it names a song in it as its next.

use std::{future::Future, pin::Pin, time::Duration};

use base64::{Engine as _, engine::general_purpose as gp};
use futures_util::{StreamExt as _, stream::FuturesOrdered};

use crate::api::{
    Result,
    cache::ApiCache,
    err,
    innertube::{Pace, Query},
    parse::{List, UNEXPECTED, continued, proto::field},
};
use crate::proto::{decode_base64url, push_varint, read_varint, varint_len};

/// Requests under way at once; more gains little and asks a lot of YouTube.
const AT_ONCE: usize = 4;
/// Songs YouTube lists a page.
const PAGE: usize = 100;
const BROWSE: u64 = 80_226_972;
/// The wait before asking again for a page that came without its list.
const BLANK_WAIT: Duration = Duration::from_secs(2);

type Answer<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

pub(super) struct Ahead<'a> {
    /// Asks for a token's page, just the once if the token was made here.
    ask: Box<dyn Fn(String, bool) -> Answer<'a> + Send + 'a>,
    pace: Box<dyn Fn() -> Pace + Send + 'a>,
    /// Under way in the list's order, the first from `row` and each a `PAGE` after.
    asked: FuturesOrdered<Answer<'a>>,
    row: u64,
    /// The list's song count; none if unknown, or once its pages must go one by one.
    pub(super) count: Option<u64>,
    /// How many more times it may ask again for pages that came without their list.
    pub(super) blanks: u32,
    blank_wait: Duration,
}

impl<'a> Ahead<'a> {
    pub(super) fn new(q: &'a Query, cache: Option<&'a ApiCache>, count: Option<u64>) -> Self {
        let ask = move |token: String, made: bool| -> Answer<'a> {
            let q = if made { q.clone().early() } else { q.clone() };
            Box::pin(async move {
                let fetch = || async { q.continuation("browse", &token).await.map_err(err) };
                let Some(cache) = cache else {
                    return fetch().await;
                };
                let locale = q.resolved_locale();
                let gl = locale.gl().unwrap_or_default();
                cache
                    .coalesce_batch(q.is_signed_in(), locale.hl(), gl, &token, fetch)
                    .await
            })
        };
        // One by one signed in, until made tokens are known to work there too.
        let count = count.filter(|_| !q.is_signed_in());
        Self::asking(ask, || q.pace(), count, BLANK_WAIT)
    }

    fn asking(
        ask: impl Fn(String, bool) -> Answer<'a> + Send + 'a,
        pace: impl Fn() -> Pace + Send + 'a,
        count: Option<u64>,
        blank_wait: Duration,
    ) -> Self {
        Self {
            ask: Box::new(ask),
            pace: Box::new(pace),
            asked: FuturesOrdered::new(),
            row: 0,
            count,
            blanks: 0,
            blank_wait,
        }
    }

    /// The page `token` leads to, with up to `room` songs wanted from it on. It may start with
    /// songs already read, where hidden ones moved the rows.
    pub(super) async fn next(&mut self, token: &str, room: usize) -> Result<List> {
        let Some((count, start)) = self.count.zip(Start::read(token)) else {
            self.stop();
            return next_list(&(self.ask)(token.to_owned(), false).await?);
        };
        let given = self.asked.is_empty();
        if given {
            self.row = start.row;
            self.asked.push_back((self.ask)(token.to_owned(), false));
        }
        if (self.pace)() == Pace::Ahead {
            for page in self.asked.len()..AT_ONCE.min(room.div_ceil(PAGE)) {
                let row = self.row.saturating_add((page * PAGE) as u64);
                if row >= count {
                    break;
                }
                self.asked.push_back((self.ask)(start.token(row), true));
            }
        }
        let row = self.row;
        self.row = row.saturating_add(PAGE as u64);
        let page = (self.asked.next().await)
            .unwrap_or_else(|| Err(UNEXPECTED.into()))
            .and_then(|body| next_list(&body));
        let failed = match page {
            Ok(list) if given || start.leads_into(&list, row) => return Ok(list),
            Ok(_) => None,
            Err(e) => Some(e),
        };
        if let Some(e) = failed {
            // The token's own page only gets another go if those beside it may have slowed it.
            let over = match (self.pace)() {
                Pace::Ahead => given && self.asked.is_empty(),
                Pace::OneByOne => given,
                Pace::Stop => true,
            };
            if over {
                return Err(e);
            }
            log::debug!("a playlist page asked for with others failed: {e}");
        }
        self.stop();
        next_list(&(self.ask)(token.to_owned(), false).await?)
    }

    /// Asks again for `token`'s page when YouTube left out its list, as it sometimes does, but
    /// not soon after a refusal.
    pub(super) async fn again(&mut self, token: &str) -> Result<List> {
        while self.blanks > 0 && (self.pace)() == Pace::Ahead {
            self.blanks -= 1;
            tokio::time::sleep(self.blank_wait).await;
            if (self.pace)() != Pace::Ahead {
                break;
            }
            if let Some(list) = continued(&(self.ask)(token.to_owned(), false).await?)? {
                return Ok(list);
            }
        }
        Err(UNEXPECTED.into())
    }

    /// Drops what is under way and asks for nothing early again.
    fn stop(&mut self) {
        self.count = None;
        self.asked = FuturesOrdered::new();
    }
}

/// An unknown shape fails rather than ending the list as whole.
pub(super) fn next_list(body: &str) -> Result<List> {
    Ok(continued(body)?.ok_or(UNEXPECTED)?)
}

/// Where a playlist's token starts its page. It holds base64 in base64: the list and
/// `params` in `outer`, `at` in those, and the row and its entry in `at`.
struct Start {
    /// Counting hidden songs.
    row: u64,
    entry: String,
    outer: Vec<u8>,
    browse: Vec<u8>,
    params: Vec<u8>,
    at: Vec<u8>,
}

impl Start {
    /// None unless laid out just as a playlist's or Liked music's is; mixes, albums and
    /// uploads go one by one.
    fn read(token: &str) -> Option<Self> {
        let part = |bytes: &[u8], number| Some(bytes.get(field(bytes, number)?)?.to_vec());
        let text = |bytes, number| String::from_utf8(part(bytes, number)?).ok();
        let decode = |text: &str| decode_base64url(text.trim_end_matches("%3D"));
        let outer = decode(token)?;
        let browse = part(&outer, BROWSE)?;
        let id = text(&browse, 2)?;
        if !id.starts_with("VLPL") && id != "VLLM" {
            return None;
        }
        let params = decode(&text(&browse, 3)?)?;
        let at = decode(text(&params, 15)?.strip_prefix("PT:")?)?;
        let start = Self {
            row: read_varint(&part(&at, 1)?, &mut 0)?,
            entry: text(&at, 4).filter(|e| !e.is_empty())?,
            outer,
            browse,
            params,
            at,
        };
        (start.token(start.row) == token).then_some(start)
    }

    /// The same list's token from `row`. YouTube goes by the row alone, so the entry stays.
    fn token(&self, row: u64) -> String {
        let encode = |bytes: Vec<u8>| gp::URL_SAFE.encode(bytes).replace('=', "%3D");
        let mut value = Vec::new();
        push_varint(&mut value, row);
        let at = with_field(&self.at, 1, &value, false);
        let at = format!("PT:{}", gp::URL_SAFE_NO_PAD.encode(at));
        let params = encode(with_field(&self.params, 15, at.as_bytes(), true));
        let browse = with_field(&self.browse, 3, params.as_bytes(), true);
        encode(with_field(&self.outer, BROWSE, &browse, true))
    }

    /// Whether `list`, read from `row` on, holds the song this names as next. Only hidden
    /// songs come between the two rows, so it is no further in than they are apart.
    fn leads_into(&self, list: &List, row: u64) -> bool {
        let Some(apart) = self.row.checked_sub(row) else {
            return false;
        };
        for (_, item) in (0..=apart).zip(list.items()) {
            let entry = (item.music_responsive_list_item_renderer.as_deref())
                .map_or("", |r| r.playlist_item_data.playlist_set_video_id.as_str());
            if entry == self.entry {
                return true;
            }
            // Without its entry, a song read twice would show twice.
            if entry.is_empty() {
                return false;
            }
        }
        false
    }
}

/// `bytes` with field `number` holding `value`, after its length if it is `sized`.
fn with_field(bytes: &[u8], number: u64, value: &[u8], sized: bool) -> Vec<u8> {
    let Some(old) = field(bytes, number) else {
        return bytes.to_vec();
    };
    let head = if sized {
        old.start.saturating_sub(varint_len(old.len() as u64))
    } else {
        old.start
    };
    let mut out = bytes[..head].to_vec();
    if sized {
        push_varint(&mut out, value.len() as u64);
    }
    out.extend_from_slice(value);
    out.extend_from_slice(&bytes[old.end..]);
    out
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        },
    };

    use serde_json::json;

    use super::super::playlist::{blanks_for, later};
    use super::*;
    use crate::api::innertube::InnerTube;
    use crate::proto::{push_bytes_field, push_varint_field};

    /// As YouTube lays a playlist's out.
    fn token(id: &str, row: usize, entry: &str) -> String {
        let encode = |bytes: Vec<u8>| gp::URL_SAFE.encode(bytes).replace('=', "%3D");
        let (mut at, mut params, mut browse, mut outer) = (vec![], vec![], vec![], vec![]);
        push_varint_field(&mut at, 1, row as u64);
        push_bytes_field(&mut at, 4, entry.as_bytes());
        let at = format!("PT:{}", gp::URL_SAFE_NO_PAD.encode(at));
        push_bytes_field(&mut params, 15, at.as_bytes());
        push_bytes_field(&mut params, 18, &[0x08, 0xba, 0x04]);
        push_varint_field(&mut params, 30, 0);
        push_bytes_field(&mut browse, 2, format!("VL{id}").as_bytes());
        push_bytes_field(&mut browse, 3, encode(params).as_bytes());
        push_bytes_field(&mut browse, 35, id.as_bytes());
        push_bytes_field(&mut outer, BROWSE, &browse);
        encode(outer)
    }

    #[test]
    fn moves_a_token_to_another_row() {
        let given = "4qmFsgJVEgtWTFBMZXhhbXBsZRo6ZWg1UVZEcERSMUZwUlVSSmVsSnJTVE5OYW1NeFVYcE9SMDFVYUVaUk1FMlNBUU1JdWdUd0FRQSUzRJoCCVBMZXhhbXBsZQ%3D%3D";
        assert_eq!(token("PLexample", 100, "23FB7275C3F18ECC"), given);
        let start = Start::read(given).unwrap();
        assert_eq!((start.row, start.entry.as_str()), (100, "23FB7275C3F18ECC"));
        for row in [0, 127, 128, 200, 16_300, 16_400] {
            let made = token("PLexample", row, "23FB7275C3F18ECC");
            assert_eq!(start.token(row as u64), made);
            assert_eq!(Start::read(&made).unwrap().row, row as u64);
        }
        assert!(Start::read(&token("LM", 100, "E")).is_some());
    }

    #[test]
    fn leaves_other_tokens_alone() {
        for id in ["RDAMPLx", "OLAK5uy_x", "SE"] {
            assert!(Start::read(&token(id, 100, "E")).is_none(), "{id}");
        }
        assert!(Start::read(&token("PLx", 100, "")).is_none(), "no entry");
        let whole = token("PLx", 100, "ENTRY");
        for len in 0..whole.len() {
            assert!(Start::read(&whole[..len]).is_none(), "cut at {len}");
        }
        for i in 0..whole.len() {
            for with in *b"A_/%" {
                let mut bent = whole.clone().into_bytes();
                bent[i] = with;
                // Any answer will do, so long as nothing panics.
                if let Some(start) = Start::read(&String::from_utf8(bent).unwrap()) {
                    start.token(u64::MAX);
                }
            }
        }
    }

    #[derive(Clone)]
    struct Song {
        id: String,
        entry: String,
        hidden: bool,
    }

    /// `n` songs, every seventh a repeat of the same one, and those `hidden` picks.
    fn songs(n: usize, hidden: impl Fn(usize) -> bool) -> Vec<Song> {
        (0..n)
            .map(|i| Song {
                id: if i % 7 == 0 {
                    "again".into()
                } else {
                    format!("song{i}")
                },
                entry: format!("{i:016X}"),
                hidden: hidden(i),
            })
            .collect()
    }

    /// Counts down when dropped, answered or not.
    struct Open(Arc<AtomicUsize>);

    impl Drop for Open {
        fn drop(&mut self) {
            self.0.fetch_sub(1, SeqCst);
        }
    }

    /// YouTube's side of a playlist: 100 songs shown a page, rows counting the hidden.
    struct Fake {
        id: &'static str,
        /// The list once this many requests have come.
        lists: Vec<(usize, Vec<Song>)>,
        /// How long the request from a row takes, and the pace left by its failing, if it does.
        answers: Box<dyn Fn(usize, bool) -> (u64, Option<Pace>) + Send + Sync>,
        pace: Mutex<Pace>,
        /// How many times the page from a row comes without its list.
        blanks: Mutex<(usize, usize)>,
        asked: AtomicUsize,
        open: Arc<AtomicUsize>,
        most: AtomicUsize,
    }

    impl Fake {
        fn new(songs: Vec<Song>) -> Self {
            Self {
                id: "PLx",
                lists: vec![(0, songs)],
                // Later pages come sooner, so none arrives in order.
                answers: Box::new(|row, _| (4 - (row / 100 % 4) as u64, None)),
                pace: Mutex::new(Pace::Ahead),
                blanks: Mutex::default(),
                asked: AtomicUsize::new(0),
                open: Arc::default(),
                most: AtomicUsize::new(0),
            }
        }

        /// The page from `row` on, as things stand now, and the next page's token.
        fn page(&self, row: usize) -> (Vec<Song>, Option<String>) {
            let asked = self.asked.load(SeqCst);
            let list = (self.lists.iter().rev()).find(|(from, _)| *from <= asked);
            let list = &list.unwrap().1;
            let shown = (list.iter().enumerate().skip(row)).filter(|(_, s)| !s.hidden);
            let page: Vec<_> = shown.take(PAGE).collect();
            let after = page.last().map_or(list.len(), |(i, _)| i + 1);
            let next = (list.get(after)).map(|s| token(self.id, after, &s.entry));
            (page.into_iter().map(|(_, s)| s.clone()).collect(), next)
        }

        fn ask(&self, asked: String, made: bool) -> Answer<'_> {
            let part = |bytes: &[u8], number| bytes[field(bytes, number).unwrap()].to_vec();
            let decode = |t: Vec<u8>| {
                let text = String::from_utf8(t).unwrap();
                decode_base64url(text.trim_end_matches("%3D").trim_start_matches("PT:")).unwrap()
            };
            let browse = part(&decode(asked.into_bytes()), BROWSE);
            let at = decode(part(&decode(part(&browse, 3)), 15));
            let row = read_varint(&part(&at, 1), &mut 0).unwrap() as usize;
            Box::pin(async move {
                self.asked.fetch_add(1, SeqCst);
                self.most
                    .fetch_max(self.open.fetch_add(1, SeqCst) + 1, SeqCst);
                let _open = Open(Arc::clone(&self.open));
                let (wait, fails) = (self.answers)(row, made);
                tokio::time::sleep(Duration::from_millis(wait)).await;
                if let Some(pace) = fails {
                    *self.pace.lock().unwrap() = pace;
                    return Err("YouTube answered 403".into());
                }
                {
                    let mut blanks = self.blanks.lock().unwrap();
                    if blanks.0 == row && blanks.1 > 0 {
                        blanks.1 -= 1;
                        return Ok(r#"{"responseContext":{}}"#.into());
                    }
                }
                let (songs, next) = self.page(row);
                let mut items: Vec<_> = (songs.iter())
                    .map(|s| {
                        json!({"musicResponsiveListItemRenderer": {"playlistItemData":
                            {"videoId": s.id, "playlistSetVideoId": s.entry}}})
                    })
                    .collect();
                items.extend(next.map(|t| {
                    json!({"continuationItemRenderer":
                        {"continuationEndpoint": {"continuationCommand": {"token": t}}}})
                }));
                Ok(json!({"onResponseReceivedActions": [
                    {"appendContinuationItemsAction": {"continuationItems": items}}]})
                .to_string())
            })
        }

        /// Reads on from the first page, up to `limit` songs in all.
        async fn read(&self, limit: usize, count: Option<u64>) -> Read {
            self.read_with(limit, count, 0).await
        }

        /// `read`, asking up to `blanks` more times for pages without their list.
        async fn read_with(&self, limit: usize, count: Option<u64>, blanks: u32) -> Read {
            let (first, next) = self.page(0);
            let mut seen: HashSet<_> = first.iter().map(|s| s.entry.clone()).collect();
            let mut pages = Ahead::asking(
                |t, made| self.ask(t, made),
                || *self.pace.lock().unwrap(),
                count,
                Duration::from_millis(1),
            );
            pages.blanks = blanks;
            let (tracks, left, whole) = later(
                &mut pages,
                "en",
                next,
                first.len(),
                limit,
                &mut seen,
                &mut HashSet::new(),
            )
            .await;
            let songs = first.into_iter().map(|s| (s.id, s.entry));
            let rest = tracks
                .into_iter()
                .map(|t| (t.id, t.set_video_id.unwrap_or_default()));
            Read {
                songs: songs.chain(rest).collect(),
                left,
                whole,
                asked: self.asked.swap(0, SeqCst),
                most: self.most.swap(0, SeqCst),
                ahead: pages.count.is_some(),
            }
        }
    }

    struct Read {
        songs: Vec<(String, String)>,
        left: Option<String>,
        whole: bool,
        asked: usize,
        most: usize,
        /// Whether it was still asking ahead at the end.
        ahead: bool,
    }

    #[tokio::test]
    async fn reads_what_one_by_one_reads() {
        let hiding: [fn(usize) -> bool; 6] = [
            |_| false,
            // One a few pages in, then the last and first rows of pages.
            |i| i == 350,
            |i| i % 100 == 99,
            |i| i % 100 == 0 && i > 0,
            |i| i.is_multiple_of(9),
            // More than a page of them.
            |i| (420..640).contains(&i),
        ];
        for (kind, hidden) in hiding.into_iter().enumerate() {
            for n in [101, 200, 201, 400, 1000, 1234] {
                let fake = Fake::new(songs(n, hidden));
                let serial = fake.read(usize::MAX, None).await;
                assert!(serial.most <= 1);
                let ahead = fake.read(usize::MAX, Some(n as u64)).await;
                assert!(ahead.songs == serial.songs, "{n} songs, hiding {kind}");
                assert!(ahead.whole && ahead.left.is_none());
                assert!(ahead.most <= AT_ONCE);
                assert!(ahead.asked <= serial.asked + 2 * AT_ONCE);
                if kind < 2 {
                    assert!(ahead.ahead, "a hidden song is no reason to stop");
                    assert_eq!(ahead.asked, serial.asked, "{n} songs, hiding {kind}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_page_without_its_list_is_asked_for_again() {
        let fake = Fake::new(songs(1000, |_| false));
        let full = fake.read(usize::MAX, None).await;
        // One by one, then ahead, where the page's own token is blank once more too.
        for (count, times) in [(None, 1), (Some(1000), 2)] {
            for waited_on in [true, false] {
                *fake.blanks.lock().unwrap() = (300, times);
                let read = (fake.read_with(usize::MAX, count, blanks_for(waited_on))).await;
                assert!(read.whole && read.songs == full.songs);
                assert_eq!(fake.blanks.lock().unwrap().1, 0);
                if count.is_none() {
                    assert_eq!(read.asked, full.asked + 1);
                }
            }
        }

        *fake.blanks.lock().unwrap() = (300, 1);
        let read = fake.read(usize::MAX, None).await;
        assert!(!read.whole, "only when every song is wanted");
    }

    #[tokio::test]
    async fn a_page_that_stays_without_its_list_fails() {
        let fake = Fake::new(songs(1000, |_| false));
        for (waited_on, asked) in [(true, 5), (false, 4)] {
            *fake.blanks.lock().unwrap() = (300, usize::MAX);
            let read = fake
                .read_with(usize::MAX, None, blanks_for(waited_on))
                .await;
            assert!(!read.whole && read.left.is_none());
            assert_eq!((read.songs.len(), read.asked), (300, asked));
        }

        for pace in [Pace::OneByOne, Pace::Stop] {
            *fake.pace.lock().unwrap() = pace;
            let read = fake.read_with(usize::MAX, None, blanks_for(true)).await;
            assert_eq!((read.whole, read.asked), (false, 3), "{pace:?}");
        }
    }

    #[tokio::test]
    async fn a_step_asks_for_no_more_than_one_by_one() {
        let hiding: [fn(usize) -> bool; 2] = [|_| false, |i| i == 250];
        for hidden in hiding {
            let fake = Fake::new(songs(3000, hidden));
            let serial = fake.read(600, None).await;
            let ahead = fake.read(600, Some(3000)).await;
            assert_eq!((serial.asked, ahead.asked), (5, 5));
            assert!(serial.songs.starts_with(&ahead.songs));
            assert!(ahead.songs.len() >= 599 && ahead.left.is_some());
            assert_eq!(ahead.most, AT_ONCE);
        }
    }

    #[tokio::test]
    async fn a_mix_goes_one_by_one() {
        let mut fake = Fake::new(songs(2000, |_| false));
        fake.id = "RDAMPLx";
        let read = fake.read(500, Some(2000)).await;
        assert_eq!((read.songs.len(), read.asked, read.most), (500, 4, 1));
    }

    #[tokio::test]
    async fn a_refusal_ahead_costs_one_round() {
        let mut fake = Fake::new(songs(2000, |_| false));
        fake.answers = Box::new(|row, made| (1, (made && row >= 800).then_some(Pace::OneByOne)));
        let read = fake.read(usize::MAX, Some(2000)).await;
        assert_eq!(read.songs.len(), 2000);
        assert!(read.whole && !read.ahead);
        assert!(read.asked <= 19 + AT_ONCE);

        // The next list goes one by one meanwhile, and could still ask ahead later.
        let next = fake.read(usize::MAX, Some(2000)).await;
        assert_eq!((next.songs.len(), next.asked, next.most), (2000, 19, 1));
        assert!(next.ahead);
    }

    #[tokio::test]
    async fn every_page_refused_stops_there() {
        let mut fake = Fake::new(songs(2000, |_| false));
        fake.answers = Box::new(|_, _| (1, Some(Pace::OneByOne)));
        let read = fake.read(usize::MAX, Some(2000)).await;
        assert_eq!(read.songs.len(), 100);
        assert!(!read.whole && read.left.is_none());
        assert_eq!(read.asked, AT_ONCE, "none asked again");
    }

    #[tokio::test]
    async fn waits_out_a_refusal_before_asking_again() {
        let mut fake = Fake::new(songs(1000, |_| false));
        // Only the page from 300 is refused ahead, and says so after its wait.
        fake.answers = Box::new(|row, made| match (row, made) {
            (300, true) => (150, Some(Pace::OneByOne)),
            _ => (1, None),
        });
        let began = std::time::Instant::now();
        let read = fake.read(usize::MAX, Some(1000)).await;
        assert!(began.elapsed() >= Duration::from_millis(150));
        assert_eq!(read.songs.len(), 1000);
        assert!(read.whole && !read.ahead);
    }

    #[tokio::test]
    async fn told_to_wait_long_it_stops_there() {
        let mut fake = Fake::new(songs(1000, |_| false));
        fake.answers = Box::new(|row, _| {
            // Refused before the good pages come, so none is asked for in between.
            if row < 300 {
                (20, None)
            } else {
                (1, Some(Pace::Stop))
            }
        });
        let read = fake.read(usize::MAX, Some(1000)).await;
        assert!(read.songs.len() <= 300 && !read.whole && read.left.is_none());
        assert_eq!(read.asked, AT_ONCE, "nothing asked after");
    }

    #[tokio::test]
    async fn a_page_slowed_by_those_beside_it_gets_another_go_alone() {
        let mut fake = Fake::new(songs(1000, |_| false));
        let lost = AtomicBool::new(false);
        fake.answers = Box::new(move |row, _| {
            let first = row == 100 && !lost.swap(true, SeqCst);
            (1, first.then_some(Pace::Ahead))
        });
        let read = fake.read(usize::MAX, Some(1000)).await;
        assert_eq!(read.songs.len(), 1000);
        assert!(read.whole && !read.ahead);

        // Alone already, it ends the list.
        let mut fake = Fake::new(songs(200, |_| false));
        fake.answers = Box::new(|row, _| (1, (row == 100).then_some(Pace::Ahead)));
        let read = fake.read(usize::MAX, Some(200)).await;
        assert_eq!((read.songs.len(), read.asked, read.whole), (100, 1, false));
    }

    #[test]
    fn signed_in_goes_one_by_one() {
        let dir = std::env::temp_dir().join(format!("lily-ahead-{}", std::process::id()));
        let q = InnerTube::new(&dir).query();
        assert_eq!(Ahead::new(&q, None, Some(2000)).count, Some(2000));
        // Without a count nothing is asked ahead.
        let q = q.with_sign_in();
        assert_eq!(Ahead::new(&q, None, Some(2000)).count, None);
    }

    #[tokio::test]
    async fn a_page_that_fails_keeps_those_before_it() {
        let mut fake = Fake::new(songs(2000, |_| false));
        fake.answers = Box::new(|row, _| (1, (row >= 700).then_some(Pace::OneByOne)));
        let ahead = fake.read(usize::MAX, Some(2000)).await;
        let serial = fake.read(usize::MAX, None).await;
        assert_eq!(serial.songs.len(), 700);
        assert!(ahead.songs == serial.songs);
        for read in [serial, ahead] {
            assert!(!read.whole && read.left.is_none());
        }
    }

    #[tokio::test]
    async fn a_list_that_changes_loses_and_doubles_nothing_more() {
        let hiding: [fn(usize) -> bool; 3] =
            [|_| false, |i| i % 130 == 40, |i| i % 100 == 0 && i > 0];
        for (kind, hidden) in hiding.into_iter().enumerate() {
            let old = songs(1000, hidden);
            let mut shorter = old.clone();
            shorter.remove(5);
            let mut longer = old.clone();
            longer.insert(5, songs(1001, |_| false).pop().unwrap());
            for at in 1..=9 {
                for (new, may_lose) in [(&shorter, 1), (&longer, 0)] {
                    let mut fake = Fake::new(old.clone());
                    fake.lists.push((at, new.clone()));
                    let read = fake.read(usize::MAX, Some(1000)).await;
                    let once: HashSet<_> = read.songs.iter().map(|(_, e)| e).collect();
                    assert_eq!(once.len(), read.songs.len(), "none twice, {kind} at {at}");
                    let shown = old.iter().filter(|s| !s.hidden);
                    let lost = shown.filter(|s| !once.contains(&s.entry)).count();
                    // YouTube goes by the row, so one by one loses the song that moved up too.
                    assert!(lost <= may_lose, "{lost} lost, {kind} at {at}");
                    let ordered = read.songs.is_sorted_by_key(|(_, e)| e);
                    assert!(ordered, "in order, {kind} at {at}");
                }
            }
        }
    }

    #[tokio::test]
    async fn leaving_stops_what_is_under_way() {
        let mut fake = Fake::new(songs(2000, |_| false));
        fake.answers = Box::new(|_, _| (60_000, None));
        let wait = Duration::from_millis(20);
        let left = tokio::time::timeout(wait, fake.read(usize::MAX, Some(2000))).await;
        assert!(left.is_err());
        assert_eq!(fake.most.load(SeqCst), AT_ONCE);
        assert_eq!(fake.open.load(SeqCst), 0);
    }
}
