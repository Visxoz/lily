//! What the host and guests say to each other, as strict protobuf: a message
//! with anything missing, repeated or out of range is refused whole.

use std::ops::RangeInclusive;

use icu_properties::{
    CodePointMapData, CodePointSetData,
    props::{
        CanonicalCombiningClass, DefaultIgnorableCodePoint, Emoji, EmojiPresentation,
        GeneralCategory, GeneralCategoryGroup,
    },
};

use super::invite::is_private_text;
use crate::{
    api::is_video_id,
    proto::{self, Value, push_bytes_field, push_varint_field},
};

/// The most songs a `Message::Queue` carries, the one playing first.
pub const QUEUE_LIMIT: usize = 21;
const MEMBER_LIMIT: usize = 8;
/// The most a message may hold unsealed, in bytes.
const MAX_LEN: usize = 8_000;
pub const NAME_LEN: usize = 64;
/// The longest a song or a position in one may be, in seconds.
pub const DAY_S: u32 = 86_400;
const DAY_MS: u32 = DAY_S * 1_000;

/// Someone in a Jam, by the slot the relay gave them; the host is 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub slot: u8,
    pub name: String,
}

impl Member {
    pub fn new(slot: u8, name: &str) -> Self {
        let mut name = plain(name, NAME_LEN);
        if name.is_empty() {
            name.push_str("Guest");
        }
        Self { slot, name }
    }
}

/// A song in the shared queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub entry_id: u32,
    /// Empty for a song guests sit out.
    pub video_id: String,
    pub title: String,
    pub artist: String,
    pub duration_s: u32,
    pub is_video: bool,
    pub added_by: u8,
}

impl Entry {
    pub fn new(
        entry_id: u32,
        video_id: String,
        title: &str,
        artist: &str,
        duration_s: u32,
        is_video: bool,
        added_by: u8,
    ) -> Self {
        Self {
            entry_id,
            video_id,
            title: plain(title, 120),
            artist: plain(artist, 80),
            duration_s,
            is_video,
            added_by,
        }
    }
}

/// Where the host's playback was at a moment on the relay's clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    pub queue_rev: u32,
    pub entry_id: u32,
    pub position_ms: u32,
    pub at_relay_ms: i64,
    pub playing: bool,
}

impl State {
    /// The position in seconds by `now` on the relay's clock, within
    /// `duration` if it isn't 0. None for a time that can't be right.
    pub fn target(&self, now: i64, duration: f64) -> Option<f64> {
        let age = now.checked_sub(self.at_relay_ms)?;
        if !(-10_000..=i64::from(DAY_MS)).contains(&age) {
            return None;
        }
        let ms = i64::from(self.position_ms) + if self.playing { age } else { 0 };
        let day = f64::from(DAY_S);
        let end = if duration > 0.0 {
            duration.min(day)
        } else {
            day
        };
        Some((ms as f64 / 1_000.0).clamp(0.0, end))
    }
}

/// What the host lets every guest do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    pub add: bool,
    pub control: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Play,
    Pause,
    /// To this many milliseconds.
    Seek(u32),
    Next,
    Previous,
    /// To this entry of the shared queue.
    Jump(u32),
    Add {
        video_id: String,
        next: bool,
    },
    /// Asks for the roster, queue and state again.
    Resync,
}

/// Why the host didn't do what a guest asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Permission = 1,
    Limit,
    Unavailable,
    Duplicate,
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// Everyone here. `recipient` is the guest's own slot; the host leaves it
    /// 0, as each guest's copy names them.
    Roster {
        members: Vec<Member>,
        permissions: Permissions,
        recipient: u8,
    },
    /// The songs from the one playing on, always sent before a `State` in it.
    Queue {
        rev: u32,
        entries: Vec<Entry>,
    },
    State(State),
    Refused(Refusal),
    Knock {
        name: String,
    },
    /// A guest's wish; `entry_id` is the song they saw playing.
    Request {
        entry_id: u32,
        action: Action,
    },
}

impl Message {
    pub fn is_hosts(&self) -> bool {
        !matches!(self, Self::Knock { .. } | Self::Request { .. })
    }

    /// None if anything in it is past the protocol's limits.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut body = Vec::new();
        let tag = match self {
            Self::Roster {
                members,
                permissions,
                recipient,
            } => return encode_roster(members, *permissions, *recipient),
            Self::Queue { rev, entries } => {
                if entries.len() > QUEUE_LIMIT {
                    return None;
                }
                push_varint_field(&mut body, 1, u64::from(*rev));
                let mut item = Vec::new();
                for entry in entries {
                    let id = &entry.video_id;
                    if entry.duration_s > DAY_S || !(id.is_empty() || is_video_id(id)) {
                        return None;
                    }
                    item.clear();
                    push_varint_field(&mut item, 1, u64::from(entry.entry_id));
                    push_bytes_field(&mut item, 2, id.as_bytes());
                    push_bytes_field(&mut item, 3, entry.title.as_bytes());
                    push_bytes_field(&mut item, 4, entry.artist.as_bytes());
                    push_varint_field(&mut item, 5, u64::from(entry.duration_s));
                    push_varint_field(&mut item, 6, u64::from(entry.is_video));
                    push_varint_field(&mut item, 7, u64::from(entry.added_by));
                    push_bytes_field(&mut body, 2, &item);
                }
                2
            }
            Self::State(state) => {
                if state.position_ms > DAY_MS {
                    return None;
                }
                push_varint_field(&mut body, 1, u64::from(state.queue_rev));
                push_varint_field(&mut body, 2, u64::from(state.entry_id));
                push_varint_field(&mut body, 3, u64::from(state.position_ms));
                push_varint_field(&mut body, 4, u64::try_from(state.at_relay_ms).ok()?);
                push_varint_field(&mut body, 5, u64::from(state.playing));
                3
            }
            Self::Refused(reason) => {
                push_varint_field(&mut body, 1, *reason as u64);
                4
            }
            Self::Knock { name } => {
                push_bytes_field(&mut body, 1, Member::new(0, name).name.as_bytes());
                10
            }
            Self::Request { entry_id, action } => {
                push_varint_field(&mut body, 1, u64::from(*entry_id));
                action.encode(&mut body)?;
                11
            }
        };
        envelope(tag, &body)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_LEN {
            return None;
        }
        // Fields 1 to 4, 10 and 11.
        let envelope = Fields::read(bytes, 0b1100_0001_1110, 0)?;
        let tag = envelope.only(1..=11)?;
        let body = envelope.bytes(tag)?;
        Some(match tag {
            1 => {
                let fields = Fields::read(body, through(3), 1)?;
                let mut members: Vec<Member> = Vec::new();
                for item in fields.list(1) {
                    let member = Fields::read(item?, through(2), 0)?;
                    let slot = member.integer(1, u8::MAX)?;
                    if members.len() == MEMBER_LIMIT || members.iter().any(|m| m.slot == slot) {
                        return None;
                    }
                    members.push(Member::new(slot, member.text(2)?));
                }
                let permissions = fields.integer(2, 3u8)?;
                let recipient = fields.integer(3, u8::MAX)?;
                if !names(&members, recipient) {
                    return None;
                }
                Self::Roster {
                    members,
                    permissions: Permissions {
                        add: permissions & 1 != 0,
                        control: permissions & 2 != 0,
                    },
                    recipient,
                }
            }
            2 => {
                let fields = Fields::read(body, through(2), 2)?;
                let mut entries: Vec<Entry> = Vec::new();
                for item in fields.list(2) {
                    let entry = Fields::read(item?, through(7), 0)?;
                    let entry_id = entry.integer(1, u32::MAX)?;
                    let video_id = entry.text(2)?;
                    if entries.len() == QUEUE_LIMIT
                        || entries.iter().any(|e| e.entry_id == entry_id)
                        || !(video_id.is_empty() || is_video_id(video_id))
                    {
                        return None;
                    }
                    entries.push(Entry::new(
                        entry_id,
                        video_id.to_owned(),
                        entry.text(3)?,
                        entry.text(4)?,
                        entry.integer(5, DAY_S)?,
                        entry.flag(6)?,
                        entry.integer(7, u8::MAX)?,
                    ));
                }
                Self::Queue {
                    rev: fields.integer(1, u32::MAX)?,
                    entries,
                }
            }
            3 => {
                let fields = Fields::read(body, through(5), 0)?;
                Self::State(State {
                    queue_rev: fields.integer(1, u32::MAX)?,
                    entry_id: fields.integer(2, u32::MAX)?,
                    position_ms: fields.integer(3, DAY_MS)?,
                    at_relay_ms: fields.integer(4, i64::MAX)?,
                    playing: fields.flag(5)?,
                })
            }
            4 => {
                let reason: u8 = Fields::read(body, through(1), 0)?.integer(1, u8::MAX)?;
                Self::Refused(match reason {
                    1 => Refusal::Permission,
                    2 => Refusal::Limit,
                    3 => Refusal::Unavailable,
                    4 => Refusal::Duplicate,
                    5 => Refusal::Stale,
                    _ => return None,
                })
            }
            10 => {
                let fields = Fields::read(body, through(1), 0)?;
                Self::Knock {
                    name: Member::new(0, fields.text(1)?).name,
                }
            }
            _ => {
                let fields = Fields::read(body, through(9), 0)?;
                Self::Request {
                    entry_id: fields.integer(1, u32::MAX)?,
                    action: Action::decode(&fields)?,
                }
            }
        })
    }
}

/// The roster as `recipient` gets it, who must be on it.
pub fn encode_roster(
    members: &[Member],
    permissions: Permissions,
    recipient: u8,
) -> Option<Vec<u8>> {
    if members.len() > MEMBER_LIMIT || !names(members, recipient) {
        return None;
    }
    let mut body = Vec::new();
    let mut item = Vec::new();
    for member in members {
        item.clear();
        push_varint_field(&mut item, 1, u64::from(member.slot));
        push_bytes_field(&mut item, 2, member.name.as_bytes());
        push_bytes_field(&mut body, 1, &item);
    }
    let bits = u64::from(permissions.add) | (u64::from(permissions.control) << 1);
    push_varint_field(&mut body, 2, bits);
    push_varint_field(&mut body, 3, u64::from(recipient));
    envelope(1, &body)
}

/// Whether `slot` is a guest's among `members`.
fn names(members: &[Member], slot: u8) -> bool {
    slot != 0 && members.iter().any(|member| member.slot == slot)
}

fn envelope(tag: u64, body: &[u8]) -> Option<Vec<u8>> {
    let mut message = Vec::with_capacity(body.len() + 4);
    push_bytes_field(&mut message, tag, body);
    (message.len() <= MAX_LEN).then_some(message)
}

impl Action {
    fn encode(&self, body: &mut Vec<u8>) -> Option<()> {
        let (tag, value) = match self {
            Self::Play => (2, 1),
            Self::Pause => (3, 1),
            Self::Seek(ms) if *ms > DAY_MS => return None,
            Self::Seek(ms) => (4, *ms),
            Self::Next => (5, 1),
            Self::Previous => (6, 1),
            Self::Jump(entry_id) => (7, *entry_id),
            Self::Add { video_id, next } => {
                if !is_video_id(video_id) {
                    return None;
                }
                let mut add = Vec::new();
                push_bytes_field(&mut add, 1, video_id.as_bytes());
                push_varint_field(&mut add, 2, u64::from(*next));
                push_bytes_field(body, 8, &add);
                return Some(());
            }
            Self::Resync => (9, 1),
        };
        push_varint_field(body, tag, u64::from(value));
        Some(())
    }

    fn decode(fields: &Fields) -> Option<Self> {
        let tag = fields.only(2..=9)?;
        Some(match tag {
            4 => Self::Seek(fields.integer(4, DAY_MS)?),
            7 => Self::Jump(fields.integer(7, u32::MAX)?),
            8 => {
                let add = Fields::read(fields.bytes(8)?, through(2), 0)?;
                Self::Add {
                    video_id: add.text(1).filter(|id| is_video_id(id))?.to_owned(),
                    next: add.flag(2)?,
                }
            }
            _ if !fields.flag(tag)? => return None,
            2 => Self::Play,
            3 => Self::Pause,
            5 => Self::Next,
            6 => Self::Previous,
            _ => Self::Resync,
        })
    }
}

/// Past the last field number any message uses.
const FIELDS: usize = 12;

/// `known` for a message with fields 1 to `last`.
const fn through(last: u32) -> u16 {
    (1 << (last + 1)) - 2
}

/// One message's fields. Those it doesn't know are skipped, for later versions to add.
struct Fields<'a> {
    bytes: &'a [u8],
    seen: [Option<Value<'a>>; FIELDS],
}

impl<'a> Fields<'a> {
    /// `known` has a bit for each field number; only `repeated` may come twice.
    fn read(bytes: &'a [u8], known: u16, repeated: usize) -> Option<Self> {
        let mut seen = [None; FIELDS];
        for field in proto::iter_fields(bytes) {
            let (number, value) = field.ok()?;
            // A key takes 32 bits at most, its wire type included.
            if number > u64::from(u32::MAX >> 3) {
                return None;
            }
            let number = number as usize;
            if number >= FIELDS || known & (1 << number) == 0 {
                continue;
            }
            if matches!(value, Value::Fixed32(_) | Value::Fixed64(_)) {
                return None;
            }
            if number != repeated && seen[number].replace(value).is_some() {
                return None;
            }
        }
        Some(Self { bytes, seen })
    }

    /// The one field there of `numbers`, never two.
    fn only(&self, numbers: RangeInclusive<usize>) -> Option<usize> {
        let mut there = numbers.filter(|&number| self.seen[number].is_some());
        let first = there.next();
        first.filter(|_| there.next().is_none())
    }

    fn bytes(&self, number: usize) -> Option<&'a [u8]> {
        match self.seen[number]? {
            Value::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// Each of a repeated field's messages, or None for a value that isn't one.
    fn list(&self, repeated: u64) -> impl Iterator<Item = Option<&'a [u8]>> {
        proto::iter_fields(self.bytes).filter_map(move |field| match field {
            Ok((number, value)) if number == repeated => Some(match value {
                Value::Bytes(bytes) => Some(bytes),
                _ => None,
            }),
            _ => None,
        })
    }

    fn integer<T: TryFrom<u64> + PartialOrd>(&self, number: usize, most: T) -> Option<T> {
        match self.seen[number]? {
            Value::Varint(value) => T::try_from(value).ok().filter(|value| *value <= most),
            _ => None,
        }
    }

    fn flag(&self, number: usize) -> Option<bool> {
        self.integer(number, 1u8).map(|value| value == 1)
    }

    fn text(&self, number: usize) -> Option<&'a str> {
        std::str::from_utf8(self.bytes(number)?).ok()
    }
}

/// The user's own name for a Jam as it's kept: empty for none, and never an
/// invite pasted into the wrong box.
pub fn clean_name(name: &str) -> String {
    if is_private_text(name) {
        return String::new();
    }
    plain(name, NAME_LEN)
}

/// Unseen, so a name made of these would look blank or like someone else's.
fn hides(c: char) -> bool {
    matches!(
        CodePointMapData::<GeneralCategory>::new().get(c),
        GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator
    ) || CodePointSetData::new::<DefaultIgnorableCodePoint>().contains(c)
        || c == '\u{2800}'
}

/// The few hidden characters emoji and Indic scripts need, after one that takes them.
fn joins(c: char, last: char) -> bool {
    let virama = || {
        CodePointMapData::<CanonicalCombiningClass>::new().get(last)
            == CanonicalCombiningClass::Virama
    };
    match c {
        '\u{FE0F}' => CodePointSetData::new::<Emoji>().contains(last),
        '\u{200C}' => virama(),
        '\u{200D}' => {
            last == '\u{FE0F}'
                || CodePointSetData::new::<EmojiPresentation>().contains(last)
                || virama()
        }
        _ => false,
    }
}

/// Whether `c` belongs to the character before it.
fn extends(c: char) -> bool {
    c == '\u{200D}'
        || matches!(c, '\u{1F3FB}'..='\u{1F3FF}')
        || GeneralCategoryGroup::Mark.contains(CodePointMapData::<GeneralCategory>::new().get(c))
}

/// Safe to show as plain text, and at most `limit` bytes.
fn plain(text: &str, limit: usize) -> String {
    let mut clean = String::with_capacity(text.len().min(limit));
    for c in text.chars() {
        let last = clean.chars().next_back();
        if hides(c) && !last.is_some_and(|last| joins(c, last)) {
            continue;
        }
        if clean.len() + c.len_utf8() > limit {
            // Drops a cut emoji or accented letter whole rather than leaving part of it.
            let mut cut = c;
            while (extends(cut) || clean.ends_with('\u{200D}'))
                && let Some(part) = clean.pop()
            {
                cut = part;
            }
            break;
        }
        clean.push(c);
    }
    clean.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "abcdefghijk";

    fn number(field: u64, value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        push_varint_field(&mut bytes, field, value);
        bytes
    }

    fn nested(field: u64, parts: &[&[u8]]) -> Vec<u8> {
        let mut bytes = Vec::new();
        push_bytes_field(&mut bytes, field, &parts.concat());
        bytes
    }

    fn named(slot: u8, name: &str) -> Member {
        Member::new(slot, name)
    }

    #[test]
    fn messages_survive_the_trip_and_no_cut_one_does() {
        let state = State {
            queue_rev: u32::MAX,
            entry_id: u32::MAX,
            position_ms: DAY_MS,
            at_relay_ms: i64::MAX,
            playing: true,
        };
        let entries: Vec<Entry> = (0..21)
            .map(|at| {
                let id = if at == 0 { "" } else { ID };
                let (title, artist) = ("🎻".repeat(60), "a".repeat(100));
                Entry::new(at, id.into(), &title, &artist, DAY_S, true, u8::MAX)
            })
            .collect();
        assert_eq!((entries[0].title.len(), entries[0].artist.len()), (120, 80));
        let mut messages = vec![
            Message::State(state),
            Message::Queue {
                rev: u32::MAX,
                entries,
            },
            Message::Roster {
                members: (0..8).map(|slot| named(slot, "Guest")).collect(),
                permissions: Permissions {
                    add: true,
                    control: true,
                },
                recipient: 7,
            },
            Message::Knock {
                name: "Guest".into(),
            },
            Message::Refused(Refusal::Duplicate),
        ];
        let add = Action::Add {
            video_id: ID.into(),
            next: true,
        };
        for action in [
            Action::Play,
            Action::Pause,
            Action::Seek(DAY_MS),
            Action::Next,
            Action::Previous,
            Action::Jump(u32::MAX),
            add,
            Action::Resync,
        ] {
            messages.push(Message::Request {
                entry_id: u32::MAX,
                action,
            });
        }
        for message in messages {
            let bytes = message.encode().unwrap();
            assert_eq!(Message::decode(&bytes).as_ref(), Some(&message));
            let newer = [bytes.as_slice(), &number(12, 1)].concat();
            assert_eq!(Message::decode(&newer).as_ref(), Some(&message));
            for cut in 0..bytes.len() {
                assert_eq!(Message::decode(&bytes[..cut]), None, "{message:?} at {cut}");
            }
        }
    }

    #[test]
    fn names_keep_their_letters_and_nothing_unseen() {
        let controls = "\u{0}\u{1f}\u{7f}\u{202e}\u{202c}\u{2067}\u{200e}\u{2028}\n";
        let knock = |name: &str| {
            let bytes = nested(10, &[&nested(1, &[name.as_bytes()])]);
            match Message::decode(&bytes) {
                Some(Message::Knock { name }) => name,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(knock(controls), "Guest");
        assert_eq!(
            knock(&format!("A{controls}{}", "🛹".repeat(200))),
            format!("A{}", "🛹".repeat(15))
        );
        let unseen =
            "\u{3164}\u{115F}\u{1160}\u{FFA0}\u{2800}\u{034F}\u{200D}\u{FE0F}\u{AD}\u{E0061}";
        assert_eq!(named(1, unseen).name, "Guest");
        assert_eq!(named(1, &format!("A{unseen}da\u{200D}")).name, "Ada");
        for name in [
            "👩🏽\u{200D}💻",
            "🏳️\u{200D}🌈",
            "❤️\u{200D}🔥",
            "ශ\u{0DCA}\u{200D}රී",
            "Zoë",
            "김민준",
            "さくら",
            "Владимир",
        ] {
            assert_eq!(named(1, name).name, name);
        }
        // No room for the laptop, so the whole emoji goes.
        let long = "a".repeat(NAME_LEN - 12);
        assert_eq!(named(1, &format!("{long}👩🏽\u{200D}💻")).name, long);
        assert_eq!(clean_name(" Ada \n"), "Ada");
        assert_eq!(clean_name("lily://jam/oops"), "");
    }

    fn song(entry: u64, id: &str, secs: u64, video: u64, slot: u64) -> Vec<u8> {
        nested(
            2,
            &[
                &number(1, entry),
                &nested(2, &[id.as_bytes()]),
                &nested(3, &[]),
                &nested(4, &[]),
                &number(5, secs),
                &number(6, video),
                &number(7, slot),
            ],
        )
    }

    fn queue_of(rev: u64, songs: &[u8]) -> Vec<u8> {
        nested(2, &[&number(1, rev), songs])
    }

    /// Slot 7 and one more, sent to `recipient`.
    fn roster_of(slot: u64, permissions: u64, recipient: &[u8]) -> Vec<u8> {
        let member = |slot| nested(1, &[&number(1, slot), &nested(2, &[])]);
        nested(
            1,
            &[
                &number(2, permissions),
                &member(7),
                &member(slot),
                recipient,
            ],
        )
    }

    fn state_of(field: u64, value: u64) -> Vec<u8> {
        let fields: Vec<Vec<u8>> = (1..=5)
            .map(|at| number(at, if at == field { value } else { 0 }))
            .collect();
        nested(3, &[&fields.concat()])
    }

    fn request_of(entry: u64, action: &[u8]) -> Vec<u8> {
        nested(11, &[&number(1, entry), action])
    }

    #[test]
    fn a_roster_names_the_guest_its_for() {
        let own = number(3, 255);
        assert!(Message::decode(&roster_of(255, 0, &own)).is_some());
        for recipient in [
            vec![],
            number(3, 0),
            number(3, 3),
            number(3, 256),
            number(3, u64::MAX),
            nested(3, &[]),
            [own.as_slice(), &own].concat(),
        ] {
            assert_eq!(Message::decode(&roster_of(255, 0, &recipient)), None);
        }
    }

    #[test]
    fn every_number_keeps_to_its_range() {
        type Make = fn(u64) -> Vec<u8>;
        let own = |slot, permissions| roster_of(slot, permissions, &number(3, 7));
        assert!(Message::decode(&own(0, 0)).is_some());
        let most = u64::from(u32::MAX);
        let tests: [(u64, Make); 16] = [
            (255, |n| roster_of(n, 0, &number(3, 7))),
            (3, |n| roster_of(0, n, &number(3, 7))),
            (255, |n| queue_of(0, &song(0, "", 0, 0, n))),
            (86_400, |n| queue_of(0, &song(0, "", n, 0, 0))),
            (1, |n| queue_of(0, &song(0, "", 0, n, 0))),
            (most, |n| queue_of(0, &song(n, "", 0, 0, 0))),
            (most, |n| queue_of(n, &[])),
            (most, |n| state_of(1, n)),
            (most, |n| state_of(2, n)),
            (86_400_000, |n| state_of(3, n)),
            (i64::MAX as u64, |n| state_of(4, n)),
            (1, |n| state_of(5, n)),
            (86_400_000, |n| request_of(0, &number(4, n))),
            (most, |n| request_of(n, &number(7, 0))),
            (most, |n| request_of(0, &number(7, n))),
            (1, |n| {
                let add = nested(8, &[&nested(1, &[ID.as_bytes()]), &number(2, n)]);
                request_of(0, &add)
            }),
        ];
        for (at, (limit, make)) in tests.into_iter().enumerate() {
            for n in [0, limit] {
                assert!(Message::decode(&make(n)).is_some(), "test {at} at {n}");
            }
            for n in [limit + 1, u64::MAX] {
                assert_eq!(Message::decode(&make(n)), None, "test {at} at {n}");
            }
        }
    }

    #[test]
    fn refuses_whats_malformed_or_hostile() {
        for reason in [0, 6, u64::MAX] {
            assert_eq!(Message::decode(&nested(4, &[&number(1, reason)])), None);
        }
        for action in [2, 3, 5, 6, 9] {
            for flag in [0, 2, u64::MAX] {
                assert_eq!(Message::decode(&request_of(0, &number(action, flag))), None);
            }
        }
        for id in ["", "abcdefghij", "abcdefghijkl", "abcd.efghij"] {
            let add = nested(8, &[&nested(1, &[id.as_bytes()]), &number(2, 1)]);
            assert_eq!(Message::decode(&request_of(0, &add)), None, "{id}");
            if !id.is_empty() {
                let queue = queue_of(0, &song(0, id, 0, 0, 0));
                assert_eq!(Message::decode(&queue), None);
            }
        }
        let queue = |count: u64, step: u64| {
            let songs: Vec<Vec<u8>> = (0..count).map(|at| song(at * step, "", 0, 0, 0)).collect();
            queue_of(0, &songs.concat())
        };
        assert!(Message::decode(&queue(21, 1)).is_some());
        let members: Vec<Vec<u8>> = (1..=9)
            .map(|slot| nested(1, &[&number(1, slot), &nested(2, &[])]))
            .collect();
        let knock = nested(10, &[&nested(1, &[])]);
        let overflow = [[0x60].as_slice(), &[0x80; 9], &[2]].concat();
        for bytes in [
            queue(22, 1),
            queue(2, 0),
            nested(1, &[&number(2, 0), &members.concat(), &number(3, 7)]),
            nested(10, &[&nested(1, &[&[0xFF]])]),
            nested(10, &[&nested(1, &[&[0; 8_000]])]),
            [knock.as_slice(), &knock].concat(),
            [knock.as_slice(), &[0]].concat(),
            [knock.as_slice(), &overflow].concat(),
            request_of(0, &[number(2, 1), number(3, 1)].concat()),
            nested(10, &[&nested(1, &[]), &[0x0D, 1, 2, 3, 4]]),
        ] {
            assert_eq!(Message::decode(&bytes), None, "{bytes:?}");
        }
        // Whatever comes, it never panics.
        let mut seed = 77u64;
        for len in 0..512 {
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    (seed >> 32) as u8
                })
                .collect();
            let _ = Message::decode(&bytes);
            let _ = super::super::frame::Frame::parse(&bytes);
        }
    }

    #[test]
    fn a_target_moves_only_while_playing_and_never_trusts_a_wild_time() {
        let state = State {
            queue_rev: 1,
            entry_id: 1,
            position_ms: 5_000,
            at_relay_ms: 100_000,
            playing: true,
        };
        assert_eq!(state.target(102_500, 0.0), Some(7.5));
        assert_eq!(state.target(102_500, 6.0), Some(6.0));
        assert_eq!(state.target(90_000, 0.0), Some(0.0));
        assert_eq!(state.target(89_999, 0.0), None);
        assert_eq!(state.target(100_000 + i64::from(DAY_MS) + 1, 0.0), None);
        let paused = State {
            playing: false,
            ..state
        };
        assert_eq!(paused.target(102_500, 0.0), Some(5.0));
        let wild = State {
            at_relay_ms: i64::MIN,
            ..state
        };
        assert_eq!(wild.target(1, 0.0), None);
    }
}
