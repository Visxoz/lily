//! Seeks by a streamed MP4's own index (`sidx`), which gives every fragment's place, as
//! Symphonia only walks from one to the next, each hop another request.

use super::{
    decode::{be, leaf, probe},
    source::{Download, StreamReader},
};
use crate::mp4;
use std::{
    io::{Cursor, Error, ErrorKind, Read, Result, Seek, SeekFrom},
    ops::{Range, RangeInclusive},
    sync::Arc,
};
use symphonia::core::{
    errors::Error as SymphoniaError,
    formats::FormatReader,
    io::{MediaSource, MediaSourceStream},
};

/// The most taken as a file's head, well past what a day of audio's index needs.
const MAX_HEAD: u64 = 1024 * 1024;

/// Enough of a fragment's header to reach its time, which comes before its sample table.
const MOOF_START: u64 = 1024;

/// A box's size and type.
const BOX_HEADER: u32 = 8;

pub struct Index {
    download: Arc<Download>,
    /// The file up to the end of its index.
    head: Vec<u8>,
    /// The index's entries in `head`, each a fragment's size, duration and flags.
    entries: Range<usize>,
    /// Where the first fragment starts.
    first: u64,
    /// From the start of the fragment the demuxer was opened at to the latest it has read.
    read: RangeInclusive<i64>,
}

impl Index {
    /// The index of a stream whose head was just read, if it's one to go by.
    pub fn of(download: &Arc<Download>) -> Option<Self> {
        let mut start = [0; 8];
        if !download.streamed()
            || download.read_held(0, &mut start) < start.len()
            || start[4..] != *b"ftyp"
        {
            return None;
        }
        let total = download.total();
        let mut reader = download.reader();
        let (mut at, mut moov) = (0, false);
        for _ in 0..mp4::MAX_BOXES {
            // The demuxer has been this far, so none of it is waited for.
            let (kind, body, end) = mp4::next_box(&mut reader, at, total.min(MAX_HEAD))?;
            match &kind {
                b"moov" => moov = true,
                b"moof" | b"mdat" => return None,
                b"sidx" if moov => {
                    let mut head = vec![0; end as usize];
                    if download.read_held(0, &mut head) < head.len() {
                        return None;
                    }
                    let (entries, offset) = parse(&head[body as usize..])?;
                    return Some(Self {
                        download: Arc::clone(download),
                        entries: body as usize + entries.start..body as usize + entries.end,
                        first: end.checked_add(offset)?,
                        head,
                        read: 0..=0,
                    });
                }
                _ => {}
            }
            at = end;
        }
        None
    }

    /// Where the fragment holding `ts` is, in bytes and in time; the last one past the end.
    fn fragment(&self, ts: i64) -> (u64, Range<i64>) {
        let (mut next, mut found) = ((self.first, 0), (self.first, 0));
        for entry in self.head[self.entries.clone()].as_chunks::<12>().0 {
            found = next;
            let [size, duration] = [0, 4].map(|at| be(entry, at).map_or(0, u32::from_be_bytes));
            next = (
                next.0.saturating_add(size.into()),
                next.1 + i64::from(duration),
            );
            if ts < next.1 {
                break;
            }
        }
        (found.0, found.1..next.1)
    }

    /// The time the fragment at `at` says it starts at, if one is there.
    fn time_at(&self, at: u64) -> Result<Option<i64>> {
        // Read in one go first, so a lost connection isn't taken for a wrong place.
        let mut reader = self.download.reader();
        reader.seek(SeekFrom::Start(at))?;
        let mut moof = Vec::new();
        reader.take(MOOF_START).read_to_end(&mut moof)?;
        Ok(start_time(&mut Cursor::new(moof)))
    }

    /// A demuxer that starts at the fragment holding `ts`, and that fragment's time.
    /// None if the current one has been there, unless `spent`, or has to walk there.
    pub fn jump(&self, ts: i64, spent: bool) -> Result<Option<(Box<dyn FormatReader>, i64)>> {
        let (at, Range { start, end }) = self.fragment(ts);
        // Past the end, a failed seek would send the current one back to its start.
        if !spent && ts < end && self.read.contains(&start) {
            return Ok(None);
        }
        // The index is only trusted where the fragment itself agrees.
        if self.time_at(at)? == Some(start)
            && let Some(format) = self.open(at)?
        {
            return Ok(Some((format, start)));
        }
        // Walking only goes forward, so from the top for anything before the current one.
        if ts >= *self.read.start() {
            return Ok(None);
        }
        let format = self.open(self.head.len() as u64)?;
        Ok(format.map(|format| (format, 0)))
    }

    fn open(&self, at: u64) -> Result<Option<Box<dyn FormatReader>>> {
        let mut head = self.head.clone();
        let gap = at - head.len() as u64;
        if gap > 0 {
            let Some(size) = u32::try_from(gap).ok().filter(|&size| size >= BOX_HEADER) else {
                return Ok(None);
            };
            // One box to skip over, so everything after it keeps its place in the file.
            // Its header only hides that of the box really there.
            head.extend(size.to_be_bytes());
            head.extend(b"mdat");
        }
        let view = View {
            head,
            reader: self.download.reader(),
        };
        let stream = MediaSourceStream::new(Box::new(view), Default::default());
        let mut format = probe(stream, "audio/mp4").map_err(Error::other)?;
        // Reading a packet jumps over that box, where a seek would first fetch its last 64 KB.
        match format.next_packet() {
            Ok(Some(_)) => Ok(Some(format)),
            Err(SymphoniaError::IoError(e)) if e.kind() != ErrorKind::UnexpectedEof => Err(e),
            _ => Ok(None),
        }
    }

    /// The demuxer in use now starts at `start`.
    pub fn restart(&mut self, start: i64) {
        self.read = start..=start;
    }

    /// Where the demuxer in use counts from.
    pub fn start(&self) -> i64 {
        *self.read.start()
    }

    /// Turns the demuxer's own time into the file's, noting how far it has read.
    pub fn place(&mut self, ts: i64) -> i64 {
        let (start, end) = (self.start(), *self.read.end());
        let ts = start.saturating_add(ts);
        self.read = start..=end.max(ts);
        ts
    }
}

/// Where a `sidx` body's entries are, and how far past the box the first fragment starts.
/// Only for an index of fragments counting from zero, not one of further indexes.
fn parse(body: &[u8]) -> Option<(Range<usize>, u64)> {
    let (start, offset, at) = match *body.first()? {
        0 => (
            u32::from_be_bytes(be(body, 12)?).into(),
            u32::from_be_bytes(be(body, 16)?).into(),
            20,
        ),
        1 => (
            u64::from_be_bytes(be(body, 12)?),
            u64::from_be_bytes(be(body, 20)?),
            28,
        ),
        _ => return None,
    };
    let count = usize::from(u16::from_be_bytes(be(body, at + 2)?));
    let entries = at + 4..at + 4 + count * 12;
    let nested = |entry: &[u8; 12]| entry[0] & 0x80 != 0;
    (start == 0 && !body.get(entries.clone())?.as_chunks().0.iter().any(nested))
        .then_some((entries, offset))
}

/// When the fragment whose header starts `moof` begins.
fn start_time(moof: &mut Cursor<Vec<u8>>) -> Option<i64> {
    let (kind, body, end) = mp4::next_box(moof, 0, u64::MAX)?;
    if kind != *b"moof" {
        return None;
    }
    let (body, end) = mp4::find_child(moof, body, end, *b"traf")?;
    let (_, end) = mp4::find_child(moof, body, end, *b"tfdt")?;
    let time = leaf(moof, end, |b| match *b.first()? {
        0 => Some(u32::from_be_bytes(be(b, 4)?).into()),
        1 => Some(u64::from_be_bytes(be(b, 4)?)),
        _ => None,
    })?;
    i64::try_from(time).ok()
}

/// A stream under another head.
struct View {
    head: Vec<u8>,
    reader: StreamReader,
}

impl Read for View {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let at = self.reader.stream_position()?;
        let Some(mut head) = self.head.get(at as usize..).filter(|h| !h.is_empty()) else {
            return self.reader.read(buf);
        };
        let n = head.read(buf)?;
        self.reader.seek(SeekFrom::Current(n as i64))?;
        Ok(n)
    }
}

impl Seek for View {
    fn seek(&mut self, to: SeekFrom) -> Result<u64> {
        self.reader.seek(to)
    }
}

impl MediaSource for View {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.reader.byte_len()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        audio::{
            Keep,
            decode::{
                Decoded, Decoder,
                tests::{FRAGMENTS, FRAMES, fragmented, full, hear},
            },
            source::{
                Source,
                tests::{Behind, URL, served},
            },
        },
        mp4::mp4_box,
        streams::sabr::tests::segmented,
    };
    use std::time::Duration;

    const FRAGMENT_SECS: f64 = (FRAMES * 1_024) as f64 / 44_100.0;
    const FRAGMENT: u32 = FRAMES * 1_024;

    /// The time that lands on one of the file's samples, past the 1,000 cut from its start.
    fn at_sample(n: u32) -> f64 {
        (f64::from(n - 1_000) + 0.25) / 44_100.0
    }

    /// Pads fragments out so they spread over the stream's blocks.
    const WIDE: usize = 300 * 1024;

    /// A `sidx` of (size, duration) entries, with its earliest time and first offset.
    fn sidx(start: u32, offset: u32, entries: &[(u32, u32)]) -> Vec<u8> {
        let head = [1, 44_100, start, offset, entries.len() as u32];
        let entries = entries.iter().flat_map(|&(size, secs)| [size, secs, 0]);
        full(
            b"sidx",
            0,
            &head.into_iter().chain(entries).collect::<Vec<_>>(),
        )
    }

    /// One spread over several blocks, with an index of them or without.
    pub(in crate::audio) fn spread(indexed: bool) -> Vec<u8> {
        fragmented(WIDE, false, |all| {
            if indexed { sidx(0, 0, all) } else { Vec::new() }
        })
    }

    /// Seeks all over `bytes` by its index and by walking, which must sound the same.
    /// Returns the most blocks either one asked for at once.
    fn same_as_walking(bytes: &[u8], behind: Behind, what: &str) -> (usize, usize) {
        let (jumped, jump_log) = served(bytes.to_vec(), behind, usize::MAX);
        let (walked, walk_log) = served(bytes.to_vec(), behind, usize::MAX);
        let asked = || {
            let (jumped, walked) = (jump_log.lock().unwrap(), walk_log.lock().unwrap());
            (jumped.len(), walked.len())
        };
        same_sound(&jumped, &walked, asked, what)
    }

    fn same_sound(
        jumped: &Arc<Download>,
        walked: &Arc<Download>,
        asked: impl Fn() -> (usize, usize),
        what: &str,
    ) -> (usize, usize) {
        let mut jumps = Decoder::stream(jumped, "audio/mp4").unwrap();
        let mut walks = Decoder::open(walked.reader(), "audio/mp4").unwrap();
        let mut most = (0, 0);
        let end = FRAGMENTS as f64 * FRAGMENT_SECS;
        for (secs, packets) in [
            (end * 0.6, 3),
            (end * 0.6, 60),
            (end * 0.62, 1),
            (end * 0.2, 90),
            (end * 0.9, 2),
            (end + 5.0, 20),
            (end - 0.1, usize::MAX),
            (end * 0.5, 5),
            (f64::MAX, 5),
            (FRAGMENT_SECS * 7.0, 1),
            (0.0, usize::MAX),
            (end - 0.03, usize::MAX),
            (0.01, 50),
            // The last sample before a fragment, its first and the one after.
            (at_sample(FRAGMENT * 17 - 1), 3),
            (at_sample(FRAGMENT * 17), 3),
            (at_sample(FRAGMENT * 17 + 1), 3),
            (at_sample(FRAGMENT * 5), 3),
            (at_sample(FRAGMENT * 5 - 1), 3),
        ] {
            let before = asked();
            assert_eq!(jumps.seek(secs), walks.seek(secs), "{what}: to {secs}");
            let heard = hear(&mut jumps, packets);
            assert!(heard == hear(&mut walks, packets), "{what}: from {secs}");
            if packets < 10 {
                let after = asked();
                most = (
                    most.0.max(after.0 - before.0),
                    most.1.max(after.1 - before.1),
                );
            }
        }
        jumped.cancel();
        walked.cancel();
        most
    }

    #[test]
    fn far_seeks_sound_the_same_and_skip_what_is_between() {
        for (behind, placed) in [
            (Behind::Held, false),
            (Behind::Spilled, false),
            (Behind::Dropped, false),
            (Behind::Dropped, true),
        ] {
            let bytes = fragmented(WIDE, placed, |all| sidx(0, 0, all));
            let (jumping, walking) = same_as_walking(&bytes, behind, &format!("{behind:?}"));
            assert!(jumping <= 2, "asked for {jumping} blocks");
            assert!(walking >= 4, "walking asked for only {walking}");
        }
        // With a gap before the first fragment, too.
        for gap in [8, 24] {
            let bytes = fragmented(WIDE, false, |all| {
                [
                    sidx(0, gap, all),
                    mp4_box(b"free", &vec![0; gap as usize - 8]),
                ]
                .concat()
            });
            let (jumping, _) = same_as_walking(&bytes, Behind::Dropped, "gap");
            assert!(jumping <= 2, "asked for {jumping} blocks");
        }
    }

    #[test]
    fn a_seek_past_the_end_fetches_nothing_again() {
        let (download, log) = served(spread(true), Behind::Dropped, usize::MAX);
        let mut decoder = Decoder::stream(&download, "audio/mp4").unwrap();
        hear(&mut decoder, FRAGMENTS * FRAMES as usize - 5);
        let before = log.lock().unwrap().len();
        let past = FRAGMENTS as f64 * FRAGMENT_SECS + 5.0;
        assert!(decoder.seek(past).is_err());
        assert!(!hear(&mut decoder, 1).is_empty(), "plays right on");
        let log = log.lock().unwrap();
        let (played, since) = log.split_at(before);
        assert!(!since.iter().any(|block| played.contains(block)));
        drop(log);
        download.cancel();
    }

    fn in_segments(bytes: &[u8], keep: Option<Keep>) -> Arc<Download> {
        let size = bytes.len() as u64;
        let first = bytes.windows(4).position(|w| w == b"moof").unwrap() - 4;
        let source = Source {
            url: URL.into(),
            size,
            headers: Vec::new(),
            head: Vec::new(),
            sabr: Some(Arc::new(segmented(bytes.to_vec(), first, FRAGMENTS))),
            pinned: None,
        };
        let refresh = Box::new(|_| Err("no other".into()));
        Download::start_shared(source, refresh, keep, false, None, None)
    }

    #[test]
    fn a_stream_in_segments_seeks_the_same() {
        let bytes = spread(true);
        let jumped = in_segments(&bytes, None);
        // A download with no readers left stops.
        let _held = jumped.reader();
        drop(Decoder::stream(&jumped, "audio/mp4").unwrap());
        assert!(Index::of(&jumped).is_some());
        let (walked, _) = served(bytes, Behind::Dropped, usize::MAX);
        same_sound(&jumped, &walked, || (0, 0), "in segments");
    }

    #[test]
    fn what_a_jump_skips_is_still_fetched_and_kept() {
        let bytes = spread(true);
        let path = std::env::temp_dir().join(format!("lily-jump-{}.audio", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let to = path.clone();
        let (tx, written) = std::sync::mpsc::channel();
        let keep = Keep {
            path: path.clone(),
            kept: Box::new(move |write| {
                crate::settings::write_atomic_parts(&to, write)?;
                let _ = tx.send(());
                Ok(())
            }),
        };
        let download = in_segments(&bytes, Some(keep));
        // Paused, it fetches nothing behind the jump, so the gap is sure to be there.
        download.set_paused(true);
        let mut decoder = Decoder::stream(&download, "audio/mp4").unwrap();
        decoder.seek(20.0).unwrap();
        let middle = bytes.len() as u64 / 2;
        assert_eq!(download.read_held(middle, &mut [0]), 0, "skipped");
        download.set_paused(false);
        written.recv_timeout(Duration::from_secs(30)).unwrap();
        let kept = std::fs::read(&path).unwrap() == bytes;
        // Back among what was skipped.
        let (walked, _) = served(bytes, Behind::Held, usize::MAX);
        let mut walks = Decoder::open(walked.reader(), "audio/mp4").unwrap();
        assert_eq!(decoder.seek(9.0), walks.seek(9.0));
        let same = hear(&mut decoder, usize::MAX) == hear(&mut walks, usize::MAX);
        download.cancel();
        walked.cancel();
        drop((decoder, download));
        let _ = std::fs::remove_file(&path);
        assert!(kept && same);
    }

    #[test]
    fn a_fragment_with_its_sound_before_it_plays() {
        // Near enough to still be buffered, and far off.
        for pad in [0, WIDE] {
            let sound = 6 * FRAMES as usize + pad;
            let mdat = sound + 8;
            let mut bytes = fragmented(pad, false, |all| sidx(0, mdat as u32, all));
            let start = bytes.windows(4).position(|w| w == b"mfhd").unwrap() - 12;
            let size = (bytes.len() - start) / FRAGMENTS;
            for fragment in bytes[start..].chunks_exact_mut(size) {
                let trun = fragment.windows(4).position(|w| w == b"trun").unwrap();
                let back = -(sound as i32);
                fragment[trun + 12..trun + 16].copy_from_slice(&back.to_be_bytes());
                fragment.rotate_right(mdat);
            }
            // A header is only taken in once some sound follows it.
            bytes.extend(mp4_box(b"mdat", &[]));
            let (jumping, _) =
                same_as_walking(&bytes, Behind::Held, &format!("sound before it, {pad}"));
            assert!(jumping <= 2, "asked for {jumping} blocks");
        }
    }

    #[test]
    fn a_sound_is_not_the_same_everywhere() {
        let bytes = fragmented(0, false, |all| sidx(0, 0, all));
        let (download, _) = served(bytes, Behind::Held, usize::MAX);
        let mut decoder = Decoder::stream(&download, "audio/mp4").unwrap();
        let mut at = |fragment: f64| {
            decoder.seek(fragment * FRAGMENT_SECS + 0.5).unwrap();
            hear(&mut decoder, 4)
        };
        let (near, far) = (at(3.0), at(20.0));
        assert!(near.len() == far.len() && near != far);
        assert!(near.iter().any(|s| s.abs() > 1e-4));
        download.cancel();
    }

    #[test]
    fn an_index_that_lies_or_means_something_else_is_walked_past() {
        type Make = fn(&[(u32, u32)]) -> Vec<u8>;
        let cases: [(&str, Make); 14] = [
            ("none", |_| Vec::new()),
            ("empty", |_| sidx(0, 0, &[])),
            ("nested", |all| {
                sidx(
                    0,
                    0,
                    &all.iter().map(|e| (e.0 | 1 << 31, e.1)).collect::<Vec<_>>(),
                )
            }),
            ("sizes off", |all| {
                sidx(
                    0,
                    0,
                    &all.iter().map(|e| (e.0 + 4, e.1)).collect::<Vec<_>>(),
                )
            }),
            ("times off", |all| {
                sidx(
                    0,
                    0,
                    &all.iter().map(|e| (e.0, e.1 - 1)).collect::<Vec<_>>(),
                )
            }),
            ("half the times", |all| {
                sidx(
                    0,
                    0,
                    &all.iter().map(|e| (e.0, e.1 / 2)).collect::<Vec<_>>(),
                )
            }),
            ("no times", |all| {
                sidx(0, 0, &all.iter().map(|e| (e.0, 0)).collect::<Vec<_>>())
            }),
            ("huge", |_| sidx(0, 0, &[(u32::MAX >> 1, u32::MAX); 9])),
            ("offset past the end", |all| sidx(0, u32::MAX, all)),
            ("starts late", |all| sidx(1_024, 0, all)),
            ("too few", |all| sidx(0, 0, &all[..5])),
            ("too many", |all| {
                sidx(0, 0, &[all, all, &[(0, 0)]].concat())
            }),
            ("two fragments each", |all| {
                sidx(
                    0,
                    0,
                    &all.chunks(2)
                        .map(|e| (e[0].0 * 2, e[0].1 * 2))
                        .collect::<Vec<_>>(),
                )
            }),
            ("two", |all| {
                let (a, b) = all.split_at(FRAGMENTS / 2);
                let second = sidx(0, a.iter().map(|e| e.0).sum(), b);
                [sidx(0, second.len() as u32, a), second].concat()
            }),
        ];
        for (what, make) in cases {
            for placed in [false, true] {
                same_as_walking(&fragmented(0, placed, make), Behind::Held, what);
            }
        }
    }

    #[test]
    fn a_damaged_index_never_plays_the_wrong_place() {
        let bytes = fragmented(0, false, |all| sidx(0, 0, all));
        let at = bytes.windows(4).position(|w| w == b"sidx").unwrap();
        // From past the box's own size and version, which decide whether the file opens at
        // all, to its end, as walking needs the fragments themselves whole.
        let len = 20 + FRAGMENTS * 12;
        // All of what comes before the entries, then every fifth byte, so each part of one.
        for n in (0..20).chain((20..len).step_by(5)) {
            let mut damaged = bytes.clone();
            damaged[at + 8 + n] ^= 1 << (n % 8);
            let (download, _) = served(damaged.clone(), Behind::Held, 1);
            let opens = Decoder::open(download.reader(), "audio/mp4").is_ok();
            download.cancel();
            if opens {
                same_as_walking(&damaged, Behind::Held, &format!("damage {n}"));
            }
        }
    }

    #[test]
    fn reads_only_an_index_of_fragments_from_zero() {
        let body = |boxed: Vec<u8>| boxed[8..].to_vec();
        let good = body(sidx(0, 7, &[(10, 20), (30, 40)]));
        assert_eq!(parse(&good), Some((24..48, 7)));
        for cut in 0..good.len() {
            assert_eq!(parse(&good[..cut]), None, "cut at {cut}");
        }
        let wide = [1 << 24, 1, 44_100, 0, 0, 1, 2, 1, 10, 20, 0];
        let wide: Vec<u8> = wide.iter().flat_map(|w: &u32| w.to_be_bytes()).collect();
        assert_eq!(parse(&wide), Some((32..44, (1 << 32) + 2)));
        assert_eq!(parse(&body(sidx(1, 0, &[(10, 20)]))), None);
        assert_eq!(parse(&body(sidx(0, 0, &[(1, 1), (1 << 31, 1)]))), None);
        let mut newer = good;
        newer[0] = 2;
        assert_eq!(parse(&newer), None);
    }

    #[test]
    fn a_connection_lost_on_the_way_plays_on_from_what_is_held() {
        let (download, _) = served(spread(true), Behind::Held, 1);
        let mut decoder = Decoder::stream(&download, "audio/mp4").unwrap();
        hear(&mut decoder, 3);
        let e = decoder.seek(20.0).unwrap_err();
        assert!(e.contains("connection lost"), "{e}");
        let held = Decoder::open(download.reader(), "audio/mp4").map(|mut d| {
            hear(&mut d, 3);
            hear(&mut d, 3)
        });
        assert!(hear(&mut decoder, 3) == held.unwrap(), "plays right on");
        // Back within what's held still works, and what isn't fails as it always has.
        assert!(decoder.seek(1.5).is_ok());
        assert!(!hear(&mut decoder, 3).is_empty());
        let mut out = Vec::new();
        while let Ok(Decoded::Samples) = decoder.decode_next(&mut out) {}
        assert!(decoder.decode_next(&mut out).is_err());
        download.cancel();
    }
}
