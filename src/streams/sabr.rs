//! SABR audio streaming over UMP framing, used when YouTube withholds direct
//! audio URLs on the PO-token path.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt, io,
    ops::Bound,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, LOCATION, USER_AGENT};
use tokio::sync::Notify;
use url::Url;

use super::premium::WEB_REMIX_VERSION;
use crate::proto::{
    Value as PbValue, decode_base64url, parse_fields, push_bytes_field, push_varint_field,
    read_varint,
};

/// No part of a song comes near this, so a larger one means a broken answer.
pub const MAX_PART: usize = 2 << 20;
/// Cap on boundary-segment remainder bytes carried into the next range call.
const MAX_BUFFERED: usize = 256 << 10;
const UMP_SHRINK_CAP: usize = 512 << 10;
const UMP_KEEP_CAP: usize = 256 << 10;
const MAX_SEGMENTS: usize = 4096;
const LEAD_MS: i64 = 2000;
const MAX_STALLS: u32 = 3;
const MAX_RESTARTS: u32 = 6;
const MAX_REDIRECTS: usize = 10;
const MAX_BACKOFF_MS: u64 = 10_000;
const MAX_FIELD_VALUE: i64 = 1 << 40;
/// WEB_REMIX client number in SABR's `ClientInfo`.
const CLIENT_NAME: i64 = 67;
/// Audio alone, no video or captions.
const AUDIO_ONLY: i64 = 1;

mod part {
    pub const MEDIA_HEADER: usize = 20;
    pub const MEDIA: usize = 21;
    pub const MEDIA_END: usize = 22;
    pub const NEXT_REQUEST_POLICY: usize = 35;
    pub const REDIRECT: usize = 43;
    pub const ERROR: usize = 44;
    pub const RELOAD_PLAYER: usize = 46;
    pub const CONTEXT_UPDATE: usize = 57;
    pub const PROTECTION_STATUS: usize = 58;
    pub const CONTEXT_POLICY: usize = 59;
}

/// What every SABR request for one format repeats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SabrDetails {
    pub video_id: String,
    pub last_modified: u64,
    pub xtags: Option<String>,
    /// Decoded `videoPlaybackUstreamerConfig` bytes.
    pub config: Vec<u8>,
    pub duration_ms: i64,
}

/// Shared cancellation signal bridging `Download::cancel()` into async SABR hooks.
#[derive(Default)]
pub struct Cancel {
    flag: AtomicBool,
    notify: Notify,
}

impl Cancel {
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    pub async fn cancelled(&self) {
        // Register the waiter before re-checking the flag so no cancel is missed.
        let notified = self.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[derive(Debug)]
pub enum SabrError {
    Malformed,
    Status(u16),
    Server,
    Stalled,
    Refused,
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for SabrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed => f.write_str("malformed SABR answer"),
            Self::Status(code) => write!(f, "SABR answered {code}"),
            Self::Server => f.write_str("SABR reported a server error"),
            Self::Stalled => f.write_str("SABR stopped sending media"),
            Self::Refused => f.write_str("SABR refused the PO token"),
            Self::Cancelled => f.write_str("SABR download cancelled"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SabrError {}

impl SabrError {
    pub fn is_connection(&self) -> bool {
        matches!(self, Self::Io(_))
    }

    pub fn is_refused(&self) -> bool {
        matches!(self, Self::Refused | Self::Status(403))
    }
}

/// UMP's own varint: leading 1-bits of the first byte name its length, value
/// little-endian (not protobuf's varint).
pub fn ump_varint(bytes: &[u8], at: &mut usize) -> Option<usize> {
    let first = *bytes.get(*at)? as usize;
    let len = if first < 0x80 {
        1
    } else if first < 0xC0 {
        2
    } else if first < 0xE0 {
        3
    } else if first < 0xF0 {
        4
    } else {
        5
    };
    if bytes.len() - *at < len {
        return None;
    }
    let b = |off: usize| bytes[*at + off] as usize;
    let value = match len {
        1 => first,
        2 => (first & 0x3F) | (b(1) << 6),
        3 => (first & 0x1F) | (b(1) << 5) | (b(2) << 13),
        4 => (first & 0x0F) | (b(1) << 4) | (b(2) << 12) | (b(3) << 20),
        _ => b(1) | (b(2) << 8) | (b(3) << 16) | (b(4) << 24),
    };
    *at += len;
    Some(value)
}

/// Reads UMP-framed parts across arbitrary network chunk boundaries.
#[derive(Default)]
pub struct UmpReader {
    buffer: Vec<u8>,
    start: usize,
}

impl UmpReader {
    pub fn is_at_part_boundary(&self) -> bool {
        self.start == self.buffer.len()
    }

    pub fn append(&mut self, data: &[u8]) {
        if self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
            if self.buffer.capacity() > UMP_SHRINK_CAP {
                self.buffer.shrink_to(UMP_KEEP_CAP.max(data.len()));
            }
        } else if self.start > 0
            && (self.start >= self.buffer.len() / 2
                || self.buffer.len().saturating_add(data.len()) > self.buffer.capacity())
        {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        self.buffer.extend_from_slice(data);
    }

    pub fn next(&mut self) -> Result<Option<(usize, &[u8])>, SabrError> {
        let mut index = self.start;
        let (Some(part_type), Some(size)) = (
            ump_varint(&self.buffer, &mut index),
            ump_varint(&self.buffer, &mut index),
        ) else {
            return Ok(None);
        };
        if size > MAX_PART {
            return Err(SabrError::Malformed);
        }
        if self.buffer.len() - index < size {
            return Ok(None);
        }
        self.start = index + size;
        Ok(Some((part_type, &self.buffer[index..self.start])))
    }
}

fn first_varint(fields: &[(u64, PbValue<'_>)], number: u64) -> Option<u64> {
    fields.iter().find_map(|(n, v)| match (*n == number, v) {
        (true, PbValue::Varint(val)) => Some(*val),
        _ => None,
    })
}

fn first_bytes<'a>(fields: &[(u64, PbValue<'a>)], number: u64) -> Option<&'a [u8]> {
    fields.iter().find_map(|(n, v)| match (*n == number, v) {
        (true, PbValue::Bytes(val)) => Some(*val),
        _ => None,
    })
}

fn unpack_varints(bytes: &[u8]) -> Vec<u64> {
    let mut at = 0;
    let mut values = Vec::new();
    while at < bytes.len() {
        match read_varint(bytes, &mut at) {
            Some(v) => values.push(v),
            None => break,
        }
    }
    values
}

/// Where a SABR segment lies in the file and in song time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MediaHeader {
    id: usize,
    itag: u32,
    is_init: bool,
    sequence: Option<i64>,
    start: i64,
    length: i64,
    start_ms: i64,
    duration_ms: i64,
}

impl MediaHeader {
    fn parse(payload: &[u8]) -> Option<Self> {
        let fields = parse_fields(payload)?;
        let id = usize::try_from(first_varint(&fields, 1)?).ok()?;
        let itag = u32::try_from(first_varint(&fields, 3)?).ok()?;
        let length = i64::try_from(first_varint(&fields, 14)?).ok()?;
        let is_init = first_varint(&fields, 8) == Some(1);
        let sequence = first_varint(&fields, 9)
            .map(i64::try_from)
            .transpose()
            .ok()?;
        let start_raw = first_varint(&fields, 6);
        let start = i64::try_from(start_raw.unwrap_or(0)).ok()?;
        let start_ms = i64::try_from(first_varint(&fields, 11).unwrap_or(0)).ok()?;
        let duration_ms = i64::try_from(first_varint(&fields, 12).unwrap_or(0)).ok()?;
        let bounded = |v: i64| (0..=MAX_FIELD_VALUE).contains(&v);
        if ![start, length, start_ms, duration_ms, sequence.unwrap_or(0)]
            .into_iter()
            .all(bounded)
            || length <= 0
            || (!is_init && (sequence.is_none() || start_raw.is_none()))
        {
            return None;
        }
        Some(Self {
            id,
            itag,
            is_init,
            sequence,
            start,
            length,
            start_ms,
            duration_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Run {
    first: i64,
    last: i64,
    start_ms: i64,
    end_ms: i64,
}

struct SabrRequest<'a> {
    player_ms: i64,
    initialised: bool,
    run: Option<&'a Run>,
    token: Option<&'a [u8]>,
    cookie: Option<&'a [u8]>,
    contexts: &'a SabrContexts,
}

impl SabrRequest<'_> {
    fn encode(&self, itag: u32, details: &SabrDetails) -> Vec<u8> {
        let mut format = Vec::with_capacity(32);
        push_varint_field(&mut format, 1, u64::from(itag));
        push_varint_field(&mut format, 2, details.last_modified);
        if let Some(xtags) = &details.xtags {
            push_bytes_field(&mut format, 3, xtags.as_bytes());
        }

        let mut scratch = Vec::with_capacity(64);
        let mut body = Vec::with_capacity(128 + details.config.len());

        push_varint_field(&mut scratch, 28, self.player_ms.max(0) as u64);
        push_varint_field(&mut scratch, 40, AUDIO_ONLY as u64);
        push_bytes_field(&mut body, 1, &scratch);

        if self.initialised {
            push_bytes_field(&mut body, 2, &format);
        }
        if let Some(run) = self.run {
            let start_ms = run.start_ms.max(0) as u64;
            let duration = run.end_ms.saturating_sub(run.start_ms).max(0) as u64;
            scratch.clear();
            push_varint_field(&mut scratch, 1, start_ms);
            push_varint_field(&mut scratch, 2, duration);
            push_varint_field(&mut scratch, 3, 1000);

            let mut buffered = Vec::with_capacity(format.len() + scratch.len() + 32);
            push_bytes_field(&mut buffered, 1, &format);
            push_varint_field(&mut buffered, 2, start_ms);
            push_varint_field(&mut buffered, 3, duration);
            push_varint_field(&mut buffered, 4, run.first.max(0) as u64);
            push_varint_field(&mut buffered, 5, run.last.max(0) as u64);
            push_bytes_field(&mut buffered, 6, &scratch);
            push_bytes_field(&mut body, 3, &buffered);
        }
        push_bytes_field(&mut body, 5, &details.config);
        push_bytes_field(&mut body, 16, &format);

        scratch.clear();
        push_bytes_field(&mut scratch, 1, b"en");
        push_varint_field(&mut scratch, 16, CLIENT_NAME as u64);
        push_bytes_field(&mut scratch, 17, WEB_REMIX_VERSION.as_bytes());

        let mut context = Vec::with_capacity(scratch.len() + 64);
        push_bytes_field(&mut context, 1, &scratch);
        if let Some(token) = self.token {
            push_bytes_field(&mut context, 2, token);
        }
        if let Some(cookie) = self.cookie {
            push_bytes_field(&mut context, 3, cookie);
        }
        for (&kind, value) in &self.contexts.held {
            if self.contexts.active.contains(&kind) {
                scratch.clear();
                push_varint_field(&mut scratch, 1, kind as u64);
                push_bytes_field(&mut scratch, 2, value);
                push_bytes_field(&mut context, 5, &scratch);
            } else {
                push_varint_field(&mut context, 6, kind as u64);
            }
        }
        push_bytes_field(&mut body, 19, &context);
        body
    }
}

/// Context blobs googlevideo asks to have echoed back across SABR requests.
#[derive(Default)]
struct SabrContexts {
    held: BTreeMap<i64, Vec<u8>>,
    active: HashSet<i64>,
}

impl SabrContexts {
    #[cfg(test)]
    fn sent(&self) -> Vec<(i64, Vec<u8>)> {
        self.held
            .iter()
            .filter(|(k, _)| self.active.contains(k))
            .map(|(&k, v)| (k, v.clone()))
            .collect()
    }

    #[cfg(test)]
    fn unsent(&self) -> Vec<i64> {
        self.held
            .keys()
            .filter(|k| !self.active.contains(k))
            .copied()
            .collect()
    }

    fn update(&mut self, payload: &[u8]) {
        let Some(fields) = parse_fields(payload) else {
            return;
        };
        let (Some(kind), Some(value)) = (first_varint(&fields, 1), first_bytes(&fields, 3)) else {
            return;
        };
        let key = kind as i64;
        // Write policy 2 keeps an existing value.
        if first_varint(&fields, 5) != Some(2) || !self.held.contains_key(&key) {
            self.held.insert(key, value.to_vec());
        }
        if first_varint(&fields, 4) == Some(1) {
            self.active.insert(key);
        }
    }

    fn apply_policy(&mut self, payload: &[u8]) {
        let Some(fields) = parse_fields(payload) else {
            return;
        };
        for (number, value) in fields {
            let mut apply = |v: u64| {
                let kind = v as i64;
                match number {
                    1 => {
                        self.active.insert(kind);
                    }
                    2 => {
                        self.active.remove(&kind);
                    }
                    3 => {
                        self.held.remove(&kind);
                        self.active.remove(&kind);
                    }
                    _ => {}
                }
            };
            match value {
                PbValue::Varint(v) => apply(v),
                PbValue::Bytes(packed) => {
                    for v in unpack_varints(packed) {
                        apply(v);
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Segment {
    length: i64,
    start_ms: i64,
}

/// Remainder of a boundary segment already received past a range's end.
struct Leftover {
    start: i64,
    data: Vec<u8>,
    cursor: usize,
}

impl Leftover {
    fn available(&self) -> usize {
        self.data.len() - self.cursor
    }

    fn end(&self) -> i64 {
        self.start + self.available() as i64
    }

    fn is_empty(&self) -> bool {
        self.cursor >= self.data.len()
    }

    fn take(&mut self, at: i64, end: i64) -> Option<Vec<u8>> {
        if at < self.start || at >= self.end() || at >= end {
            return None;
        }
        let offset = self.cursor + (at - self.start) as usize;
        let count = (end.min(self.end()) - at) as usize;
        let slice = if offset + count == self.data.len() {
            let mut moved = std::mem::take(&mut self.data);
            if offset > 0 {
                moved.drain(..offset);
            }
            self.cursor = 0;
            moved
        } else {
            self.cursor = offset + count;
            self.data[offset..offset + count].to_vec()
        };
        self.start = at + count as i64;
        Some(slice)
    }
}

/// Completed SABR run saved so the next consecutive range resumes without restarting.
#[derive(Clone)]
struct Continuation {
    run: Run,
    byte_end: i64,
}

struct SessionState {
    url: String,
    details: SabrDetails,
    cookie: Option<Vec<u8>>,
    contexts: SabrContexts,
    requests: u64,
    segments: BTreeMap<i64, Segment>,
    init_length: Option<i64>,
    token: Option<Vec<u8>>,
    leftover: Option<Leftover>,
    continuation: Option<Continuation>,
    /// Bumped per `fetch_range` so a superseded seek cannot clobber newer state.
    delivery_id: u64,
}

impl SessionState {
    fn record_segment(&mut self, start: i64, length: i64, start_ms: i64) {
        if self.segments.len() >= MAX_SEGMENTS && !self.segments.contains_key(&start) {
            // Drop the oldest byte offset first so a newly inserted seek target stays cached.
            self.segments.pop_first();
        }
        self.segments.insert(start, Segment { length, start_ms });
    }
}

#[derive(Default)]
struct Answer {
    progressed: bool,
    backoff_ms: u64,
    restart: Option<i64>,
    pending: bool,
    rejected: bool,
    reload: bool,
}

/// One blocking SABR transport call: returns status + readable response stream.
pub(crate) type Transport = Box<
    dyn Fn(&str, &str, Vec<u8>) -> Result<(u16, Box<dyn io::Read + Send>), SabrError> + Send + Sync,
>;

/// Reloads a lapsed SABR address for the same encode.
pub(crate) type Reload =
    Box<dyn Fn(&Arc<Cancel>) -> Result<(String, SabrDetails), SabrError> + Send + Sync>;

pub(crate) type TokenFn = Box<dyn Fn(&str, &Arc<Cancel>) -> Option<String> + Send + Sync>;
pub(crate) type DiscardFn = Box<dyn Fn() + Send + Sync>;

/// Fetches or discards PO tokens on demand for this SABR session.
pub(crate) struct TokenHooks {
    pub token: TokenFn,
    pub discard: DiscardFn,
}

/// Stateful SABR byte-range fetcher shared across a download's lifetime.
pub struct SabrSession {
    state: Mutex<SessionState>,
    pub itag: u32,
    pub last_modified: u64,
    length: i64,
    user_agent: String,
    transport: Transport,
    tokens: TokenHooks,
    reload: Reload,
}

impl SabrSession {
    pub fn new(
        url: String,
        itag: u32,
        length: u64,
        user_agent: String,
        details: SabrDetails,
        tokens: TokenHooks,
        reload: Reload,
    ) -> Self {
        Self::with_transport(
            url,
            itag,
            length,
            user_agent,
            details,
            Box::new(live_transport),
            tokens,
            reload,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_transport(
        url: String,
        itag: u32,
        length: u64,
        user_agent: String,
        details: SabrDetails,
        transport: Transport,
        tokens: TokenHooks,
        reload: Reload,
    ) -> Self {
        let last_modified = details.last_modified;
        Self {
            state: Mutex::new(SessionState {
                url,
                details,
                cookie: None,
                contexts: SabrContexts::default(),
                requests: 0,
                segments: BTreeMap::new(),
                init_length: None,
                token: None,
                leftover: None,
                continuation: None,
                delivery_id: 0,
            }),
            itag,
            last_modified,
            length: i64::try_from(length).unwrap_or(i64::MAX),
            user_agent,
            transport,
            tokens,
            reload,
        }
    }

    fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save_continuation(
        &self,
        run: Option<Run>,
        run_byte_end: Option<i64>,
        leftover: Option<Leftover>,
        delivery_id: u64,
        cancel: &Arc<Cancel>,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        let mut state = self.lock();
        if state.delivery_id != delivery_id {
            return;
        }
        state.leftover = leftover.filter(|l| !l.is_empty());
        state.continuation = match (run, run_byte_end) {
            (Some(run), Some(byte_end)) => Some(Continuation { run, byte_end }),
            _ => None,
        };
    }

    /// Streams `[start, end)` sequentially to `on_bytes` through `buf`, stopping
    /// early if `on_bytes` returns `false`, `cancel` fires, or `wait` cancels.
    pub fn fetch_range(
        &self,
        start: u64,
        end: u64,
        cancel: &Arc<Cancel>,
        buf: &mut [u8],
        mut on_bytes: impl FnMut(u64, &[u8]) -> bool,
        mut wait: impl FnMut(Duration) -> bool,
    ) -> Result<(), SabrError> {
        let mut at = i64::try_from(start).map_err(|_| SabrError::Malformed)?;
        let end = i64::try_from(end).unwrap_or(i64::MAX).min(self.length);
        if cancel.is_cancelled() || at >= end {
            return Ok(());
        }
        let (my_id, carried) = {
            let mut state = self.lock();
            state.delivery_id = state.delivery_id.wrapping_add(1);
            let id = state.delivery_id;
            let carried = state.leftover.as_mut().and_then(|l| l.take(at, end));
            if state.leftover.as_ref().is_some_and(Leftover::is_empty) {
                state.leftover = None;
            }
            (id, carried)
        };
        if let Some(carried) = carried {
            if !on_bytes(at as u64, &carried) {
                return Ok(());
            }
            at += carried.len() as i64;
            if at >= end {
                return Ok(());
            }
        }
        if cancel.is_cancelled() {
            return Ok(());
        }
        if self.lock().token.is_none() && !self.take_token(cancel) && cancel.is_cancelled() {
            return Ok(());
        }
        let (mut run, mut run_byte_end) = {
            let mut state = self.lock();
            if state.delivery_id == my_id
                && let Some(cont) = state.continuation.as_ref().filter(|c| c.byte_end == at)
            {
                (Some(cont.run.clone()), Some(cont.byte_end))
            } else {
                if state.delivery_id == my_id {
                    state.continuation = None;
                    state.leftover = None;
                }
                (None, None)
            }
        };
        let mut player_ms = run.as_ref().map_or_else(|| self.start_ms(at), |r| r.end_ms);
        let (mut stalls, mut restarts, mut rejections, mut reloads) = (0u32, 0u32, 0u32, 0u32);
        while at < end {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let (url, body) = {
                let mut state = self.lock();
                state.requests += 1;
                let number = state.requests;
                let req = SabrRequest {
                    player_ms,
                    initialised: state.init_length.is_some_and(|len| at >= len),
                    run: run.as_ref(),
                    token: state.token.as_deref(),
                    cookie: state.cookie.as_deref(),
                    contexts: &state.contexts,
                };
                let body = req.encode(self.itag, &state.details);
                let url = crate::http::set_raw_query_param(&state.url, "rn", &number.to_string());
                (url, body)
            };
            let mut answer = Answer::default();
            let mut stopped = false;
            match self.read_one(
                &url,
                body,
                &mut at,
                end,
                &mut run,
                &mut run_byte_end,
                my_id,
                &mut answer,
                cancel,
                buf,
                &mut |off, slice| {
                    if !on_bytes(off, slice) {
                        stopped = true;
                        return false;
                    }
                    true
                },
            ) {
                Ok(()) => {}
                Err(SabrError::Cancelled) => return Ok(()),
                Err(SabrError::Status(403)) if reloads == 0 => answer.reload = true,
                Err(SabrError::Status(code)) if is_transient_status(code) => {
                    answer.backoff_ms = (1000u64 << stalls.min(4)).min(MAX_BACKOFF_MS);
                }
                Err(e) => return Err(e),
            }
            if stopped || cancel.is_cancelled() || at >= end {
                return Ok(());
            }
            if answer.reload {
                reloads += 1;
                if reloads > 2 {
                    return Err(SabrError::Refused);
                }
                let (fresh_url, fresh_details) = match (self.reload)(cancel) {
                    Ok(fresh) => fresh,
                    Err(SabrError::Cancelled) => return Ok(()),
                    Err(e) => return Err(e),
                };
                run = None;
                run_byte_end = None;
                let mut state = self.lock();
                state.url = fresh_url;
                state.details = fresh_details;
                state.cookie = None;
                state.contexts = SabrContexts::default();
                if state.delivery_id == my_id {
                    state.continuation = None;
                    state.leftover = None;
                }
                continue;
            }
            if let Some(earlier) = answer.restart {
                restarts += 1;
                if restarts > MAX_RESTARTS {
                    return Err(SabrError::Stalled);
                }
                player_ms = earlier;
                run = None;
                run_byte_end = None;
                let mut state = self.lock();
                if state.delivery_id == my_id {
                    state.continuation = None;
                    state.leftover = None;
                }
                continue;
            }
            if answer.rejected {
                rejections += 1;
                if rejections >= 3 {
                    (self.tokens.discard)();
                    return Err(SabrError::Refused);
                }
                if rejections == 2 {
                    (self.tokens.discard)();
                }
                if !self.take_token(cancel) {
                    return if cancel.is_cancelled() {
                        Ok(())
                    } else {
                        Err(SabrError::Refused)
                    };
                }
            } else if answer.pending && self.lock().token.is_none() {
                self.take_token(cancel);
                if cancel.is_cancelled() {
                    return Ok(());
                }
            }
            stalls = if answer.progressed { 0 } else { stalls + 1 };
            if stalls > MAX_STALLS {
                return Err(SabrError::Stalled);
            }
            if let Some(run) = &run {
                player_ms = run.end_ms;
            }
            if answer.backoff_ms > 0 {
                let ms = answer.backoff_ms.min(MAX_BACKOFF_MS);
                if !wait(Duration::from_millis(ms)) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn read_one(
        &self,
        url: &str,
        body: Vec<u8>,
        at: &mut i64,
        end: i64,
        run: &mut Option<Run>,
        run_byte_end: &mut Option<i64>,
        delivery_id: u64,
        answer: &mut Answer,
        cancel: &Arc<Cancel>,
        buf: &mut [u8],
        on_bytes: &mut impl FnMut(u64, &[u8]) -> bool,
    ) -> Result<(), SabrError> {
        let (status, mut stream) = (self.transport)(url, &self.user_agent, body)?;
        if status != 200 {
            return Err(SabrError::Status(status));
        }
        let mut reader = UmpReader::default();
        let mut segments: HashMap<usize, (MediaHeader, i64)> = HashMap::new();
        let mut leftover: Option<Leftover> = None;
        let mut finishing_id: Option<usize> = None;
        loop {
            if cancel.is_cancelled() {
                return Err(SabrError::Cancelled);
            }
            let n = stream.read(buf).map_err(SabrError::Io)?;
            if n == 0 {
                break;
            }
            reader.append(&buf[..n]);
            while let Some((part_type, payload)) = reader.next()? {
                match part_type {
                    part::MEDIA_HEADER => {
                        let Some(header) = MediaHeader::parse(payload) else {
                            continue;
                        };
                        if header.itag != self.itag {
                            continue;
                        }
                        if *at >= end {
                            self.save_continuation(
                                run.clone(),
                                *run_byte_end,
                                leftover,
                                delivery_id,
                                cancel,
                            );
                            return Ok(());
                        }
                        {
                            let mut state = self.lock();
                            if header.is_init {
                                state.init_length = Some(header.length);
                            } else if header.sequence.is_some() {
                                state.record_segment(header.start, header.length, header.start_ms);
                            }
                        }
                        if !header.is_init && header.start > *at {
                            answer.restart = Some(self.start_ms(*at));
                            return Ok(());
                        }
                        segments.insert(header.id, (header, 0));
                    }
                    part::MEDIA => {
                        let mut index = 0;
                        let Some(id) = ump_varint(payload, &mut index) else {
                            continue;
                        };
                        let Some((header, received)) = segments.get_mut(&id) else {
                            continue;
                        };
                        let media = &payload[index..];
                        let media_len =
                            i64::try_from(media.len()).map_err(|_| SabrError::Malformed)?;
                        let position = header
                            .start
                            .checked_add(*received)
                            .ok_or(SabrError::Malformed)?;
                        let next_received = received
                            .checked_add(media_len)
                            .ok_or(SabrError::Malformed)?;
                        if next_received > header.length {
                            return Err(SabrError::Malformed);
                        }
                        *received = next_received;
                        if *at < end {
                            if position > *at {
                                return Err(SabrError::Malformed);
                            }
                            let skip = (*at - position) as usize;
                            if skip < media.len() {
                                let take = media.len().min((end - position) as usize);
                                if !on_bytes(*at as u64, &media[skip..take]) {
                                    return Ok(());
                                }
                                *at = position + take as i64;
                                answer.progressed = true;
                                if *at >= end {
                                    finishing_id = Some(id);
                                    let extra = &media[take..];
                                    if !extra.is_empty() {
                                        let keep = extra.len().min(MAX_BUFFERED);
                                        leftover = Some(Leftover {
                                            start: end,
                                            data: extra[..keep].to_vec(),
                                            cursor: 0,
                                        });
                                        if keep >= MAX_BUFFERED {
                                            self.save_continuation(
                                                run.clone(),
                                                *run_byte_end,
                                                leftover,
                                                delivery_id,
                                                cancel,
                                            );
                                            return Ok(());
                                        }
                                    }
                                }
                            }
                        } else if finishing_id == Some(id) {
                            let expected = leftover.as_ref().map_or(end, Leftover::end);
                            let buffered = leftover.as_ref().map_or(0, Leftover::available);
                            if position != expected
                                || buffered.saturating_add(media.len()) > MAX_BUFFERED
                            {
                                self.save_continuation(
                                    run.clone(),
                                    *run_byte_end,
                                    leftover,
                                    delivery_id,
                                    cancel,
                                );
                                return Ok(());
                            }
                            if !media.is_empty() {
                                match &mut leftover {
                                    Some(held) => held.data.extend_from_slice(media),
                                    None => {
                                        leftover = Some(Leftover {
                                            start: end,
                                            data: media.to_vec(),
                                            cursor: 0,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    part::MEDIA_END => {
                        let mut index = 0;
                        let Some(id) = ump_varint(payload, &mut index) else {
                            continue;
                        };
                        let Some((header, received)) = segments.remove(&id) else {
                            continue;
                        };
                        if received != header.length {
                            return Err(SabrError::Malformed);
                        }
                        if let Some(seq) = header.sequence {
                            let finish = header.start_ms.saturating_add(header.duration_ms);
                            let byte_end = header.start.saturating_add(header.length);
                            match run {
                                Some(held) if seq == held.last + 1 => {
                                    held.last = seq;
                                    held.end_ms = finish;
                                    *run_byte_end = Some(byte_end);
                                    answer.progressed = true;
                                }
                                Some(held) if seq <= held.last => {}
                                _ => {
                                    *run = Some(Run {
                                        first: seq,
                                        last: seq,
                                        start_ms: header.start_ms,
                                        end_ms: finish,
                                    });
                                    *run_byte_end = Some(byte_end);
                                    answer.progressed = true;
                                }
                            }
                        }
                        if *at >= end && (finishing_id.is_none() || finishing_id == Some(id)) {
                            self.save_continuation(
                                run.clone(),
                                *run_byte_end,
                                leftover,
                                delivery_id,
                                cancel,
                            );
                            return Ok(());
                        }
                    }
                    part::NEXT_REQUEST_POLICY => {
                        if let Some(fields) = parse_fields(payload) {
                            answer.backoff_ms =
                                first_varint(&fields, 4).unwrap_or(0).min(MAX_BACKOFF_MS);
                            if let Some(cookie) = first_bytes(&fields, 7) {
                                self.lock().cookie = Some(cookie.to_vec());
                            }
                        }
                    }
                    part::PROTECTION_STATUS => {
                        let status = parse_fields(payload).and_then(|f| first_varint(&f, 1));
                        answer.pending = status == Some(2);
                        answer.rejected = status == Some(3);
                    }
                    part::REDIRECT => {
                        let redirect = parse_fields(payload)
                            .and_then(|f| first_bytes(&f, 1))
                            .and_then(|b| std::str::from_utf8(b).ok())
                            .and_then(|s| Url::parse(s).ok())
                            .filter(|u| crate::http::within(u, &["googlevideo.com"]))
                            .ok_or(SabrError::Malformed)?;
                        self.lock().url = redirect.into();
                    }
                    part::CONTEXT_UPDATE => self.lock().contexts.update(payload),
                    part::CONTEXT_POLICY => self.lock().contexts.apply_policy(payload),
                    part::RELOAD_PLAYER => answer.reload = true,
                    part::ERROR => return Err(SabrError::Server),
                    _ => {}
                }
            }
        }
        if *at >= end {
            self.save_continuation(run.clone(), *run_byte_end, leftover, delivery_id, cancel);
            return Ok(());
        }
        if !reader.is_at_part_boundary() {
            return Err(SabrError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "SABR stream ended mid-part",
            )));
        }
        Ok(())
    }

    fn start_ms(&self, offset: i64) -> i64 {
        if offset <= 0 {
            return 0;
        }
        let (after, duration_ms) = {
            let state = self.lock();
            if let Some((&start, &seg)) = state.segments.range(..=offset).next_back()
                && offset < start.saturating_add(seg.length)
            {
                return seg.start_ms;
            }
            let after = state
                .segments
                .range((Bound::Excluded(offset), Bound::Unbounded))
                .next()
                .map(|(&start, &seg)| (start, seg));
            (after, state.details.duration_ms)
        };
        let length = self.length.max(1);
        let ms_of = |bytes: i64| ((bytes as i128 * duration_ms as i128) / length as i128) as i64;
        let guess = after.map_or_else(
            || ms_of(offset),
            |(start, seg)| seg.start_ms - ms_of(start - offset),
        );
        (guess - LEAD_MS).max(0)
    }

    fn take_token(&self, cancel: &Arc<Cancel>) -> bool {
        if cancel.is_cancelled() {
            return false;
        }
        let video_id = self.lock().details.video_id.clone();
        match (self.tokens.token)(&video_id, cancel).and_then(|token| decode_base64url(&token)) {
            Some(bytes) => {
                self.lock().token = Some(bytes);
                true
            }
            None => {
                if !cancel.is_cancelled() {
                    self.lock().token = None;
                    log::info!("{video_id}: SABR goes on without a PO token");
                }
                false
            }
        }
    }
}

fn is_transient_status(code: u16) -> bool {
    matches!(code, 408 | 429 | 500 | 502 | 503 | 504)
}

fn resolve_googlevideo_redirect(base: &Url, location: &str) -> Result<Url, SabrError> {
    let next = base.join(location).map_err(|_| SabrError::Malformed)?;
    if !crate::http::within(&next, &["googlevideo.com"]) {
        return Err(SabrError::Malformed);
    }
    Ok(next)
}

fn live_transport(
    url: &str,
    user_agent: &str,
    body: Vec<u8>,
) -> Result<(u16, Box<dyn io::Read + Send>), SabrError> {
    let mut current = Url::parse(url).map_err(|_| SabrError::Malformed)?;
    if !crate::http::within(&current, &["googlevideo.com"]) {
        return Err(SabrError::Malformed);
    }
    for hop in 0..=MAX_REDIRECTS {
        let request = crate::http::googlevideo_client()
            .post(current.as_str())
            .header(CONTENT_TYPE, "application/x-protobuf")
            .header(ACCEPT, "application/vnd.yt-ump")
            .header(ACCEPT_ENCODING, "identity")
            .header(USER_AGENT, user_agent)
            .body(body.clone());
        let response = crate::http::send_sync(request)
            .map_err(|e| SabrError::Io(io::Error::other(e.without_url().to_string())))?;
        let status = response.status().as_u16();
        // Follow only POST-preserving redirects within `googlevideo.com`.
        if matches!(status, 307 | 308) {
            if hop == MAX_REDIRECTS {
                return Err(SabrError::Malformed);
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or(SabrError::Malformed)?;
            current = resolve_googlevideo_redirect(&current, location)?;
            continue;
        }
        return Ok((status, Box::new(response)));
    }
    Err(SabrError::Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use crate::proto::push_varint;

    fn write_ump_varint(buf: &mut Vec<u8>, value: usize) {
        if value < 0x80 {
            buf.push(value as u8);
        } else if value < 0x4000 {
            buf.push(0x80 | (value & 0x3F) as u8);
            buf.push((value >> 6) as u8);
        } else if value < 0x20_0000 {
            buf.push(0xC0 | (value & 0x1F) as u8);
            buf.push(((value >> 5) & 0xFF) as u8);
            buf.push((value >> 13) as u8);
        } else if value < 0x1000_0000 {
            buf.push(0xE0 | (value & 0x0F) as u8);
            buf.push(((value >> 4) & 0xFF) as u8);
            buf.push(((value >> 12) & 0xFF) as u8);
            buf.push((value >> 20) as u8);
        } else {
            buf.push(0xF0);
            buf.extend_from_slice(&(value as u32).to_le_bytes());
        }
    }

    fn write_part(buf: &mut Vec<u8>, kind: usize, payload: &[u8]) {
        write_ump_varint(buf, kind);
        write_ump_varint(buf, payload.len());
        buf.extend_from_slice(payload);
    }

    fn media_header_pb(h: &MediaHeader) -> Vec<u8> {
        let mut out = Vec::new();
        push_varint_field(&mut out, 1, h.id as u64);
        push_varint_field(&mut out, 3, u64::from(h.itag));
        push_varint_field(&mut out, 6, h.start as u64);
        if h.is_init {
            push_varint_field(&mut out, 8, 1);
        }
        if let Some(seq) = h.sequence {
            push_varint_field(&mut out, 9, seq as u64);
        }
        push_varint_field(&mut out, 11, h.start_ms as u64);
        push_varint_field(&mut out, 12, h.duration_ms as u64);
        push_varint_field(&mut out, 14, h.length as u64);
        out
    }

    fn details() -> SabrDetails {
        SabrDetails {
            video_id: "dQw4w9WgXcQ".into(),
            last_modified: 1_700_000_000,
            xtags: Some("acont=original".into()),
            config: vec![9, 8, 7],
            duration_ms: 10_000,
        }
    }

    #[test]
    fn decodes_all_five_ump_varint_widths_and_parts() {
        for value in [
            0,
            1,
            127,
            128,
            16_383,
            16_384,
            2_097_151,
            2_097_152,
            0x1234_5678,
        ] {
            let mut raw = Vec::new();
            write_ump_varint(&mut raw, value);
            let mut at = 0;
            assert_eq!(ump_varint(&raw, &mut at), Some(value));
            assert_eq!(at, raw.len());
        }
        let mut wire = Vec::new();
        write_part(&mut wire, 20, b"abc");
        write_part(&mut wire, 21, b"defgh");
        let mut reader = UmpReader::default();
        reader.append(&wire[..4]);
        assert!(!reader.is_at_part_boundary());
        assert_eq!(reader.next().unwrap(), None);
        reader.append(&wire[4..]);
        assert_eq!(reader.next().unwrap(), Some((20, &b"abc"[..])));
        assert_eq!(reader.next().unwrap(), Some((21, &b"defgh"[..])));
        assert_eq!(reader.next().unwrap(), None);
        assert!(reader.is_at_part_boundary());
        // Appending after draining clears cleanly without memmoving old bytes.
        reader.append(&wire[..wire.len()]);
        assert_eq!(reader.start, 0);
        assert_eq!(reader.next().unwrap(), Some((20, &b"abc"[..])));

        let mut huge = Vec::new();
        write_ump_varint(&mut huge, 21);
        write_ump_varint(&mut huge, MAX_PART + 1);
        let mut reader = UmpReader::default();
        reader.append(&huge);
        assert!(matches!(reader.next(), Err(SabrError::Malformed)));
    }

    #[test]
    fn encodes_sabr_request_protobuf_fields() {
        let run = Run {
            first: 1,
            last: 2,
            start_ms: 0,
            end_ms: 4000,
        };
        let mut contexts = SabrContexts::default();
        contexts.held.insert(7, vec![6]);
        contexts.active.insert(7);
        contexts.held.insert(8, vec![]);
        let req = SabrRequest {
            player_ms: 4000,
            initialised: true,
            run: Some(&run),
            token: Some(&[1, 2, 3]),
            cookie: Some(&[4, 5]),
            contexts: &contexts,
        };
        let encoded = req.encode(251, &details());
        let fields = parse_fields(&encoded).unwrap();
        let state = parse_fields(first_bytes(&fields, 1).unwrap()).unwrap();
        assert_eq!(first_varint(&state, 28), Some(4000));
        assert_eq!(first_varint(&state, 40), Some(1));
        assert!(first_bytes(&fields, 2).is_some(), "initialised format");
        assert!(first_bytes(&fields, 3).is_some(), "buffered range");
        assert_eq!(first_bytes(&fields, 5), Some(&[9, 8, 7][..]));
        let format = parse_fields(first_bytes(&fields, 16).unwrap()).unwrap();
        assert_eq!(first_varint(&format, 1), Some(251));
        assert_eq!(first_varint(&format, 2), Some(1_700_000_000));
        assert_eq!(first_bytes(&format, 3), Some(&b"acont=original"[..]));
        let ctx = parse_fields(first_bytes(&fields, 19).unwrap()).unwrap();
        assert_eq!(first_bytes(&ctx, 2), Some(&[1, 2, 3][..]));
        assert_eq!(first_bytes(&ctx, 3), Some(&[4, 5][..]));
        assert_eq!(first_varint(&ctx, 6), Some(8));

        // Overlapping segment timestamps saturate duration to 0 instead of wrapping.
        let overlap = Run {
            first: 1,
            last: 1,
            start_ms: 5000,
            end_ms: 3000,
        };
        let req = SabrRequest {
            run: Some(&overlap),
            ..req
        };
        let encoded = req.encode(251, &details());
        let fields = parse_fields(&encoded).unwrap();
        let buffered = parse_fields(first_bytes(&fields, 3).unwrap()).unwrap();
        assert_eq!(first_varint(&buffered, 3), Some(0));
    }

    #[test]
    fn streams_sabr_media_and_rejects_off_domain_redirects() {
        let mut reply = Vec::new();
        let hdr = media_header_pb(&MediaHeader {
            id: 1,
            itag: 251,
            is_init: true,
            sequence: None,
            start: 0,
            length: 4,
            start_ms: 0,
            duration_ms: 0,
        });
        write_part(&mut reply, part::MEDIA_HEADER, &hdr);
        let mut media = Vec::new();
        write_ump_varint(&mut media, 1);
        media.extend_from_slice(b"INIT");
        write_part(&mut reply, part::MEDIA, &media);
        let mut end = Vec::new();
        write_ump_varint(&mut end, 1);
        write_part(&mut reply, part::MEDIA_END, &end);

        let hdr2 = media_header_pb(&MediaHeader {
            id: 2,
            itag: 251,
            is_init: false,
            sequence: Some(1),
            start: 4,
            length: 6,
            start_ms: 0,
            duration_ms: 1000,
        });
        write_part(&mut reply, part::MEDIA_HEADER, &hdr2);
        let mut media2 = Vec::new();
        write_ump_varint(&mut media2, 2);
        media2.extend_from_slice(b"ABCDEF");
        write_part(&mut reply, part::MEDIA, &media2);
        let mut end2 = Vec::new();
        write_ump_varint(&mut end2, 2);
        write_part(&mut reply, part::MEDIA_END, &end2);

        let reply_bytes = reply.clone();
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback?sparams=a%2Cb".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |url, _, _| {
                assert!(url.contains("sparams=a%2Cb&rn=1"));
                Ok((200, Box::new(io::Cursor::new(reply_bytes.clone()))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];
        let mut out = Vec::new();
        session
            .fetch_range(
                2,
                8,
                &cancel,
                &mut buf,
                |_, slice| {
                    out.extend_from_slice(slice);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out, b"ITABCD");

        // Rejects redirect outside googlevideo.com.
        let mut bad_redirect = Vec::new();
        let mut redir_pb = Vec::new();
        push_bytes_field(&mut redir_pb, 1, b"https://evil.example/videoplayback");
        write_part(&mut bad_redirect, part::REDIRECT, &redir_pb);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(bad_redirect.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        assert!(matches!(
            session.fetch_range(0, 10, &cancel, &mut buf, |_, _| true, |_| true),
            Err(SabrError::Malformed)
        ));

        let base = Url::parse("https://rr1.googlevideo.com/videoplayback?a=1").unwrap();
        assert!(
            resolve_googlevideo_redirect(&base, "https://rr2.googlevideo.com/videoplayback")
                .is_ok()
        );
        assert!(resolve_googlevideo_redirect(&base, "/videoplayback?b=2").is_ok());
        assert!(matches!(
            resolve_googlevideo_redirect(&base, "https://www.youtube.com/watch"),
            Err(SabrError::Malformed)
        ));
        assert!(matches!(
            resolve_googlevideo_redirect(&base, "http://rr2.googlevideo.com/videoplayback"),
            Err(SabrError::Malformed)
        ));
    }

    #[test]
    fn reloads_on_part_46_and_discards_after_protection_rejections() {
        let reloads = Arc::new(AtomicUsize::new(0));
        let reloads_cb = Arc::clone(&reloads);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);

        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            4,
            "ua".into(),
            details(),
            Box::new(move |url, _, _| {
                let n = calls_cb.fetch_add(1, Ordering::Relaxed);
                let mut wire = Vec::new();
                if n == 0 {
                    write_part(&mut wire, part::RELOAD_PLAYER, &[]);
                } else {
                    assert!(url.starts_with("https://rr2.googlevideo.com/"));
                    let hdr = media_header_pb(&MediaHeader {
                        id: 1,
                        itag: 251,
                        is_init: true,
                        sequence: None,
                        start: 0,
                        length: 4,
                        start_ms: 0,
                        duration_ms: 0,
                    });
                    write_part(&mut wire, part::MEDIA_HEADER, &hdr);
                    let mut m = Vec::new();
                    write_ump_varint(&mut m, 1);
                    m.extend_from_slice(b"DONE");
                    write_part(&mut wire, part::MEDIA, &m);
                }
                Ok((200, Box::new(io::Cursor::new(wire))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(move |_| {
                reloads_cb.fetch_add(1, Ordering::Relaxed);
                Ok((
                    "https://rr2.googlevideo.com/videoplayback".into(),
                    details(),
                ))
            }),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];
        let mut got = Vec::new();
        session
            .fetch_range(
                0,
                4,
                &cancel,
                &mut buf,
                |_, s| {
                    got.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(got, b"DONE");
        assert_eq!(reloads.load(Ordering::Relaxed), 1);

        // Protection status 3 discards tokens on 2nd and 3rd rejections and fails Refused.
        let discards = Arc::new(AtomicUsize::new(0));
        let discards_cb = Arc::clone(&discards);
        let mut rejected = Vec::new();
        let mut prot = Vec::new();
        push_varint_field(&mut prot, 1, 3);
        write_part(&mut rejected, part::PROTECTION_STATUS, &prot);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            4,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(rejected.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(move || {
                    discards_cb.fetch_add(1, Ordering::Relaxed);
                }),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        assert!(matches!(
            session.fetch_range(0, 4, &cancel, &mut buf, |_, _| true, |_| true),
            Err(SabrError::Refused)
        ));
        assert_eq!(discards.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn context_update_and_policy_follow_write_rules() {
        let mut ctx = SabrContexts::default();
        let mut upd = Vec::new();
        push_varint_field(&mut upd, 1, 5);
        push_bytes_field(&mut upd, 3, b"first");
        push_varint_field(&mut upd, 4, 1);
        ctx.update(&upd);
        assert_eq!(ctx.sent(), vec![(5, b"first".to_vec())]);

        // Policy 2 keeps existing value.
        let mut keep = Vec::new();
        push_varint_field(&mut keep, 1, 5);
        push_bytes_field(&mut keep, 3, b"second");
        push_varint_field(&mut keep, 5, 2);
        ctx.update(&keep);
        assert_eq!(ctx.sent(), vec![(5, b"first".to_vec())]);

        // Discard moves it to unsent; delete drops it completely.
        let mut pol = Vec::new();
        push_varint_field(&mut pol, 2, 5);
        ctx.apply_policy(&pol);
        assert!(ctx.sent().is_empty());
        assert_eq!(ctx.unsent(), vec![5]);

        let mut del = Vec::new();
        let mut packed = Vec::new();
        push_varint(&mut packed, 5);
        push_bytes_field(&mut del, 3, &packed);
        ctx.apply_policy(&del);
        assert!(ctx.unsent().is_empty());
    }

    #[test]
    fn eof_mid_part_is_reported_as_connection_loss() {
        let mut cut = Vec::new();
        write_ump_varint(&mut cut, part::MEDIA);
        write_ump_varint(&mut cut, 100);
        cut.extend_from_slice(&[1, 2, 3]);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(cut.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];
        let err = session
            .fetch_range(0, 10, &cancel, &mut buf, |_, _| true, |_| true)
            .unwrap_err();
        assert!(err.is_connection());
    }

    #[test]
    fn rejects_media_past_header_length_and_clamps_huge_backoff() {
        // Segment claims 3 bytes, server sends 5 -> Malformed immediately in part::MEDIA.
        let mut wire = Vec::new();
        let hdr = media_header_pb(&MediaHeader {
            id: 1,
            itag: 251,
            is_init: true,
            sequence: None,
            start: 0,
            length: 3,
            start_ms: 0,
            duration_ms: 0,
        });
        write_part(&mut wire, part::MEDIA_HEADER, &hdr);
        let mut m = Vec::new();
        write_ump_varint(&mut m, 1);
        m.extend_from_slice(b"12345");
        write_part(&mut wire, part::MEDIA, &m);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(wire.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];
        assert!(matches!(
            session.fetch_range(0, 10, &cancel, &mut buf, |_, _| true, |_| true),
            Err(SabrError::Malformed)
        ));

        // Bit-63 backoff varint clamps to MAX_BACKOFF_MS instead of wrapping negative.
        let mut policy = Vec::new();
        push_varint_field(&mut policy, 4, u64::MAX);
        let mut backoff_wire = Vec::new();
        write_part(&mut backoff_wire, part::NEXT_REQUEST_POLICY, &policy);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(backoff_wire.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let mut waited = None;
        session
            .fetch_range(
                0,
                10,
                &cancel,
                &mut buf,
                |_, _| true,
                |d| {
                    waited = Some(d);
                    false
                },
            )
            .unwrap();
        assert_eq!(waited, Some(Duration::from_millis(MAX_BACKOFF_MS)));
    }

    #[test]
    fn start_ms_finds_covering_or_next_segment_and_cancel_wakes_immediately() {
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10_000,
            "ua".into(),
            details(),
            Box::new(|_, _, _| panic!("cancelled fetch must not call transport")),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        {
            let mut state = session.lock();
            state.record_segment(1000, 2000, 1500);
            state.record_segment(6000, 2000, 6000);
        }
        assert_eq!(session.start_ms(0), 0);
        assert_eq!(session.start_ms(2000), 1500, "inside segment 1");
        // Between segments: anchored to segment 3 (6000 ms - 2000 ms - LEAD_MS 2000 ms = 2000).
        assert_eq!(session.start_ms(4000), 2000);

        // Cancelled fetch returns immediately without touching transport, and async cancelled() wakes.
        let cancel = Arc::new(Cancel::default());
        cancel.cancel();
        let mut buf = [0u8; 64];
        session
            .fetch_range(0, 100, &cancel, &mut buf, |_, _| true, |_| true)
            .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let c = Arc::new(Cancel::default());
        let c_bg = Arc::clone(&c);
        rt.block_on(async move {
            let waiter = tokio::spawn(async move {
                c_bg.cancelled().await;
            });
            tokio::task::yield_now().await;
            c.cancel();
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .unwrap()
                .unwrap();
        });
    }

    fn write_segment(buf: &mut Vec<u8>, header: &MediaHeader, chunks: &[&[u8]], end_part: bool) {
        let hdr = media_header_pb(header);
        write_part(buf, part::MEDIA_HEADER, &hdr);
        for chunk in chunks {
            let mut media = Vec::new();
            write_ump_varint(&mut media, header.id);
            media.extend_from_slice(chunk);
            write_part(buf, part::MEDIA, &media);
        }
        if end_part {
            let mut end = Vec::new();
            write_ump_varint(&mut end, header.id);
            write_part(buf, part::MEDIA_END, &end);
        }
    }

    #[test]
    fn warm_followed_by_run_serves_segment_remainder_and_resumes_with_saved_run() {
        let mut resp1 = Vec::new();
        write_segment(
            &mut resp1,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: true,
                sequence: None,
                start: 0,
                length: 4,
                start_ms: 0,
                duration_ms: 0,
            },
            &[b"INIT"],
            true,
        );
        write_segment(
            &mut resp1,
            &MediaHeader {
                id: 2,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 4,
                length: 10,
                start_ms: 0,
                duration_ms: 2000,
            },
            &[b"01234", b"56789"],
            true,
        );
        let mut resp2 = Vec::new();
        write_segment(
            &mut resp2,
            &MediaHeader {
                id: 3,
                itag: 251,
                is_init: false,
                sequence: Some(2),
                start: 14,
                length: 6,
                start_ms: 2000,
                duration_ms: 1500,
            },
            &[b"ABCDEF"],
            true,
        );

        let bodies = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let bodies_cb = Arc::clone(&bodies);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            20,
            "ua".into(),
            details(),
            Box::new(move |_, _, body| {
                bodies_cb.lock().unwrap().push(body);
                let wire = match calls_cb.fetch_add(1, Ordering::Relaxed) {
                    0 => resp1.clone(),
                    _ => resp2.clone(),
                };
                Ok((200, Box::new(io::Cursor::new(wire))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 4096];

        // First call stops mid-segment 1 (at byte 7); remainder 7..14 stays buffered.
        let mut out1 = Vec::new();
        session
            .fetch_range(
                0,
                7,
                &cancel,
                &mut buf,
                |_, s| {
                    out1.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out1, b"INIT012");
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Second call serves 7..14 from leftover, then requests segment 2 with saved run.
        let mut out2 = Vec::new();
        session
            .fetch_range(
                7,
                20,
                &cancel,
                &mut buf,
                |_, s| {
                    out2.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out2, b"3456789ABCDEF");
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        let recorded = bodies.lock().unwrap();
        let fields = parse_fields(&recorded[1]).unwrap();
        let state_pb = parse_fields(first_bytes(&fields, 1).unwrap()).unwrap();
        assert_eq!(
            first_varint(&state_pb, 28),
            Some(2000),
            "resumes at run.end_ms"
        );
        let buffered = parse_fields(first_bytes(&fields, 3).unwrap()).unwrap();
        assert_eq!(first_varint(&buffered, 4), Some(1), "run.first");
        assert_eq!(first_varint(&buffered, 5), Some(1), "run.last");
    }

    #[test]
    fn consecutive_reads_inside_leftover_make_zero_extra_requests() {
        let mut wire = Vec::new();
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 0,
                length: 12,
                start_ms: 0,
                duration_ms: 1000,
            },
            &[b"ABCDEFGHIJKL"],
            true,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            12,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| {
                calls_cb.fetch_add(1, Ordering::Relaxed);
                Ok((200, Box::new(io::Cursor::new(wire.clone()))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 64];

        let mut read = |start, end| {
            let mut out = Vec::new();
            session
                .fetch_range(
                    start,
                    end,
                    &cancel,
                    &mut buf,
                    |_, s| {
                        out.extend_from_slice(s);
                        true
                    },
                    |_| true,
                )
                .unwrap();
            out
        };
        assert_eq!(read(0, 4), b"ABCD");
        assert_eq!(read(4, 8), b"EFGH");
        assert_eq!(read(8, 12), b"IJKL");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn empty_and_out_of_bounds_ranges_preserve_leftover() {
        let mut wire = Vec::new();
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 0,
                length: 10,
                start_ms: 0,
                duration_ms: 1000,
            },
            &[b"0123456789"],
            true,
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            10,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| {
                calls_cb.fetch_add(1, Ordering::Relaxed);
                Ok((200, Box::new(io::Cursor::new(wire.clone()))))
            }),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 64];
        session
            .fetch_range(0, 4, &cancel, &mut buf, |_, _| true, |_| true)
            .unwrap();
        // Empty and past-EOF calls must leave leftover intact.
        session
            .fetch_range(4, 4, &cancel, &mut buf, |_, _| panic!("empty"), |_| true)
            .unwrap();
        session
            .fetch_range(20, 30, &cancel, &mut buf, |_, _| panic!("oob"), |_| true)
            .unwrap();
        let mut rest = Vec::new();
        session
            .fetch_range(
                4,
                10,
                &cancel,
                &mut buf,
                |_, s| {
                    rest.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(rest, b"456789");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn leftover_cursor_handles_forward_skips_without_reallocation() {
        let data = b"0123456789".to_vec();
        let ptr = data.as_ptr();
        let mut leftover = Leftover {
            start: 100,
            data,
            cursor: 0,
        };
        assert_eq!(leftover.take(90, 105), None, "before start");
        assert_eq!(leftover.take(102, 105), Some(b"234".to_vec()));
        assert_eq!(leftover.start, 105);
        assert_eq!(leftover.cursor, 5);
        assert_eq!(leftover.data.as_ptr(), ptr, "no backing reallocation");
        assert_eq!(leftover.take(107, 120), Some(b"789".to_vec()));
        assert!(leftover.is_empty());
        assert_eq!(leftover.take(110, 120), None);

        // Full consumption moves the buffer out without reallocating or copying.
        let full = b"abcdefghij".to_vec();
        let full_ptr = full.as_ptr();
        let mut leftover = Leftover {
            start: 0,
            data: full,
            cursor: 0,
        };
        let moved = leftover.take(0, 10).unwrap();
        assert_eq!(moved.as_ptr(), full_ptr);
        assert!(leftover.is_empty());
    }

    #[test]
    fn ump_reader_compacts_before_growing_and_shrinks_oversized_empty_buffer() {
        let mut reader = UmpReader {
            buffer: Vec::with_capacity(64),
            start: 0,
        };
        reader.buffer.extend_from_slice(&[0u8; 56]);
        reader.start = 24;
        let ptr = reader.buffer.as_ptr();
        // Consumed prefix < len/2, but appending 16 bytes would exceed cap=64 without compaction.
        reader.append(&[1u8; 16]);
        assert_eq!(reader.start, 0);
        assert_eq!(reader.buffer.len(), 48);
        assert_eq!(reader.buffer.capacity(), 64);
        assert_eq!(reader.buffer.as_ptr(), ptr);

        // Once drained, an oversized buffer shrinks back down toward 256 KiB.
        let mut huge = UmpReader {
            buffer: Vec::with_capacity(UMP_SHRINK_CAP + 64 * 1024),
            start: 0,
        };
        huge.append(&[7u8; 16]);
        assert!(huge.buffer.capacity() <= UMP_SHRINK_CAP);
    }

    #[test]
    fn session_segments_caps_at_4096_and_supports_backward_seeks() {
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            1_000_000,
            "ua".into(),
            details(),
            Box::new(|_, _, _| panic!("unused")),
            TokenHooks {
                token: Box::new(|_, _| None),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        {
            let mut state = session.lock();
            for seq in 0..(MAX_SEGMENTS as i64 + 32) {
                state.record_segment(seq * 100, 100, seq * 1000);
            }
            assert_eq!(state.segments.len(), MAX_SEGMENTS);
            assert!(!state.segments.contains_key(&0));
            assert!(
                state
                    .segments
                    .contains_key(&((MAX_SEGMENTS as i64 + 31) * 100))
            );
        }
        // Backward seeks past 256 segments still resolve directly in O(log n).
        assert_eq!(session.start_ms(500 * 100 + 50), 500 * 1000);

        // Inserting an earlier seek target when full evicts the oldest key rather than the new one.
        {
            let mut state = session.lock();
            state.record_segment(0, 100, 0);
            assert_eq!(state.segments.len(), MAX_SEGMENTS);
            assert!(state.segments.contains_key(&0));
        }
        assert_eq!(session.start_ms(50), 0);
    }

    #[test]
    fn superseded_delivery_id_never_overwrites_newer_leftover_or_continuation() {
        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            100,
            "ua".into(),
            details(),
            Box::new(|_, _, _| panic!("unused")),
            TokenHooks {
                token: Box::new(|_, _| None),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        {
            let mut state = session.lock();
            state.delivery_id = 2;
            state.leftover = Some(Leftover {
                start: 50,
                data: b"NEW".to_vec(),
                cursor: 0,
            });
            state.continuation = Some(Continuation {
                run: Run {
                    first: 5,
                    last: 5,
                    start_ms: 5000,
                    end_ms: 6000,
                },
                byte_end: 53,
            });
        }
        // Stale delivery 1 tries to save over delivery 2.
        session.save_continuation(
            Some(Run {
                first: 1,
                last: 1,
                start_ms: 0,
                end_ms: 1000,
            }),
            Some(10),
            Some(Leftover {
                start: 4,
                data: b"OLD".to_vec(),
                cursor: 0,
            }),
            1,
            &cancel,
        );
        let state = session.lock();
        assert_eq!(state.leftover.as_ref().unwrap().data, b"NEW");
        assert_eq!(state.continuation.as_ref().unwrap().byte_end, 53);
    }

    #[test]
    fn unrelated_media_header_and_earlier_media_end_do_not_cut_off_boundary_drain() {
        let mut wire = Vec::new();
        // Start init segment (id 1) without ending it yet.
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 1,
                itag: 251,
                is_init: true,
                sequence: None,
                start: 0,
                length: 4,
                start_ms: 0,
                duration_ms: 0,
            },
            &[b"INIT"],
            false,
        );
        // Start audio segment (id 2), crossing requested end=6, then interleave video header + init MEDIA_END.
        write_segment(
            &mut wire,
            &MediaHeader {
                id: 2,
                itag: 251,
                is_init: false,
                sequence: Some(1),
                start: 4,
                length: 8,
                start_ms: 0,
                duration_ms: 1000,
            },
            &[b"AB"],
            false,
        );
        let video_hdr = media_header_pb(&MediaHeader {
            id: 99,
            itag: 248,
            is_init: false,
            sequence: Some(1),
            start: 0,
            length: 100,
            start_ms: 0,
            duration_ms: 1000,
        });
        write_part(&mut wire, part::MEDIA_HEADER, &video_hdr);
        let mut init_end = Vec::new();
        write_ump_varint(&mut init_end, 1);
        write_part(&mut wire, part::MEDIA_END, &init_end);
        // Remaining bytes of segment 2 followed by its MEDIA_END.
        let mut tail = Vec::new();
        write_ump_varint(&mut tail, 2);
        tail.extend_from_slice(b"CDEFGH");
        write_part(&mut wire, part::MEDIA, &tail);
        let mut seg_end = Vec::new();
        write_ump_varint(&mut seg_end, 2);
        write_part(&mut wire, part::MEDIA_END, &seg_end);

        let session = SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            12,
            "ua".into(),
            details(),
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(wire.clone()))))),
            TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let cancel = Arc::new(Cancel::default());
        let mut buf = [0u8; 64];
        let mut out = Vec::new();
        session
            .fetch_range(
                0,
                6,
                &cancel,
                &mut buf,
                |_, s| {
                    out.extend_from_slice(s);
                    true
                },
                |_| true,
            )
            .unwrap();
        assert_eq!(out, b"INITAB");
        let state = session.lock();
        assert_eq!(state.leftover.as_ref().unwrap().data, b"CDEFGH");
        assert_eq!(state.continuation.as_ref().unwrap().byte_end, 12);
    }
}
