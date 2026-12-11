//! YouTube Music's InnerTube API, asked as its web player asks it.

mod auth;
pub mod masks;
mod version;

use std::{
    borrow::Cow,
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use reqwest::header::{CONTENT_ENCODING, CONTENT_TYPE, COOKIE, HeaderMap, SET_COOKIE, USER_AGENT};
use serde_json::{Value, json};

pub(in crate::api) use auth::Login;
use auth::Store;
pub use auth::{answered_signed_out, logged_in, prune_cookies};
pub(in crate::api) use version::seed as seed_version;

use crate::{http::FetchError, i18n, streams::premium::WEB_USER_AGENT};

/// Language and region sent in InnerTube's client context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ContentLocale {
    pub language: Option<Cow<'static, str>>,
    pub region: Option<Cow<'static, str>>,
}

impl ContentLocale {
    /// Strict English with no region override, for stream/tracking/date endpoints.
    pub const ENGLISH: Self = Self {
        language: Some(Cow::Borrowed("en")),
        region: None,
    };

    pub fn new(language: Option<String>, region: Option<String>) -> Self {
        Self {
            language: language.map(Cow::Owned),
            region: region.map(Cow::Owned),
        }
    }

    /// Valid YouTube `hl` code, falling back to the app language.
    pub fn hl(&self) -> &str {
        match self
            .language
            .as_deref()
            .filter(|code| i18n::is_valid_content_language(code))
        {
            Some(code) => code,
            None => i18n::youtube_language(),
        }
    }

    /// Valid ISO-3166-1 alpha-2 `gl` code, or none for automatic IP region.
    pub fn gl(&self) -> Option<&str> {
        self.region
            .as_deref()
            .filter(|code| i18n::is_valid_content_region(code))
    }
}

/// A web client YouTube answers pages to.
#[derive(Clone, Copy)]
pub struct Client {
    pub(crate) name: &'static str,
    pub(crate) id: &'static str,
    /// The built-in one; requests send `version()`.
    version: &'static str,
    pub(crate) origin: &'static str,
}

impl Client {
    /// `WEB_REMIX`'s is kept current from music.youtube.com, the rest are as built.
    pub(crate) fn version(self) -> &'static str {
        if self.id == REMIX.id {
            version::current()
        } else {
            self.version
        }
    }
}

/// YouTube Music's own, as of November 2026.
pub const REMIX: Client = Client {
    name: "WEB_REMIX",
    id: "67",
    version: "1.20261110.04.00",
    origin: "https://music.youtube.com",
};

/// YouTube's website, whose guide holds the account's current picture.
pub const WEB: Client = Client {
    name: "WEB",
    id: "1",
    version: "2.20261112.10.00",
    origin: "https://www.youtube.com",
};

/// YouTube Studio's, which skips PO tokens for Premium accounts.
pub const CREATOR: Client = Client {
    name: "WEB_CREATOR",
    id: "62",
    version: "1.20260708.06.00",
    origin: "https://www.youtube.com",
};

const RETRIES: u32 = 2;
/// Far past the largest browse answer, so a hostile one can't fill the memory.
const BODY_LIMIT: usize = 16 << 20;

#[derive(Debug, Clone)]
pub enum Error {
    /// YouTube answered with an error status, and its message.
    Status(u16, String),
    Failed(FetchError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Status(code, msg) if msg.is_empty() => write!(f, "YouTube answered {code}"),
            Error::Status(code, msg) => write!(f, "YouTube answered {code}: {msg}"),
            Error::Failed(e) => f.write_str(e.text()),
        }
    }
}

impl From<FetchError> for Error {
    fn from(error: FetchError) -> Self {
        Error::Failed(error)
    }
}

impl From<Error> for FetchError {
    fn from(error: Error) -> Self {
        match error {
            Error::Failed(e) => e,
            status @ Error::Status(..) => Self::from(status.to_string()),
        }
    }
}

impl Error {
    fn request(e: reqwest::Error) -> Self {
        Error::Failed(e.into())
    }

    /// A 403 not for want of permission, which YouTube gives in runs and then
    /// answers moments later.
    fn stray_refusal(&self) -> bool {
        matches!(self, Error::Status(403, msg) if !msg.to_ascii_lowercase().contains("permission"))
    }

    fn retries(&self) -> bool {
        matches!(self, Error::Status(code, _) if *code >= 500 || *code == 429)
            || self.stray_refusal()
    }
}

/// Signed-in requests refused in a row, and until when the rest wait, as
/// refusals come in runs.
#[derive(Default)]
struct Refusals {
    run: u32,
    paused_until: Option<Instant>,
}

/// Refusals in a row before signed-in requests pause.
const REFUSAL_RUN: u32 = 6;

/// 5 s at `REFUSAL_RUN` refusals in a row, doubling up to 40 s.
fn refusal_pause(run: u32) -> Option<Duration> {
    (run >= REFUSAL_RUN).then(|| Duration::from_secs(5 << (run - REFUSAL_RUN).min(3)))
}

#[derive(Default)]
struct VisitorState {
    id: Option<String>,
    /// Bumped on sign-in, sign-out or forget so stale responses can't re-seed it.
    generation: u64,
}

struct Inner {
    store: Store,
    refusals: Mutex<Refusals>,
    /// Woken by a signed-in request answered as signed out.
    signed_out: tokio::sync::Notify,
    visitor: Mutex<VisitorState>,
    /// Serialises `visitor.txt` writes and deletes off the async threads.
    visitor_io: Mutex<()>,
    locale: RwLock<ContentLocale>,
    /// Held while fetching a visitor ID, so callers together share one; holds
    /// its error for those that waited.
    fetching: tokio::sync::Mutex<Option<Error>>,
    fetches: AtomicU32,
}

#[derive(Clone)]
pub struct InnerTube(Arc<Inner>);

impl InnerTube {
    /// Keeps its sign-in in `dir`.
    pub fn new(dir: &std::path::Path) -> Self {
        Self(Arc::new(Inner {
            store: Store::load(dir),
            refusals: Mutex::default(),
            signed_out: tokio::sync::Notify::new(),
            visitor: Mutex::default(),
            visitor_io: Mutex::default(),
            locale: RwLock::default(),
            fetching: tokio::sync::Mutex::default(),
            fetches: AtomicU32::default(),
        }))
    }

    pub fn current_locale(&self) -> ContentLocale {
        self.0
            .locale
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Updates the default content locale.
    pub fn set_locale(&self, locale: ContentLocale) {
        *self
            .0
            .locale
            .write()
            .unwrap_or_else(PoisonError::into_inner) = locale;
    }

    /// Requests sent signed out.
    pub fn query(&self) -> Query {
        Query {
            tube: self.clone(),
            signed_in: false,
            field_mask: None,
            locale: None,
            retries: RETRIES,
            needs_visitor: true,
            watches_session: true,
            pin: None,
        }
    }

    pub fn has_login(&self) -> bool {
        self.0.store.has_login()
    }

    pub fn cookie(&self) -> Option<String> {
        self.0.store.get().map(|login| login.cookie.clone())
    }

    pub(in crate::api) fn login(&self) -> Option<Arc<Login>> {
        self.0.store.get()
    }

    /// The login held now, or `was` renewed while it's still the account held.
    pub(in crate::api) fn pin(&self, was: Option<&Pin>) -> Pin {
        match was {
            Some(Pin(was)) => Pin(was.as_ref().map(|login| self.signing_as(login).0)),
            None => Pin(self.login()),
        }
    }

    /// The stored login while it's `pin`'s account, so with renewed cookies;
    /// otherwise `pin` as it was. True for the stored one.
    fn signing_as(&self, pin: &Arc<Login>) -> (Arc<Login>, bool) {
        match self.login().filter(|held| held.same_account(pin)) {
            Some(held) => (held, true),
            None => (Arc::clone(pin), false),
        }
    }

    pub fn is_primary(&self) -> bool {
        self.0.store.is_primary()
    }

    /// Signs in with a `Cookie` header's value or a Netscape cookie file.
    pub async fn sign_in(&self, cookie: &str) -> Result<(), Error> {
        let cookie = auth::cookie_header(cookie)?;
        let login = auth::session(cookie)
            .await?
            .ok_or_else(|| Error::Failed("the cookies don't sign in to YouTube".into()))?;
        self.0.store.set(Some(login));
        self.clear_visitor();
        Ok(())
    }

    pub fn sign_out(&self) {
        self.0.store.set(None);
        self.clear_visitor();
    }

    /// Takes in the `Set-Cookie`s of `headers`, answered to a request that sent `sent`.
    pub fn take_cookies(&self, sent: &str, headers: &HeaderMap) -> bool {
        // Only lock the store for an answer that sets any.
        headers.contains_key(SET_COOKIE)
            && self.0.store.take_cookies(
                sent,
                headers
                    .get_all(SET_COOKIE)
                    .iter()
                    .filter_map(|v| v.to_str().ok()),
            )
    }

    pub fn save(&self) {
        self.0.store.save();
    }

    /// Waits for a signed-in request answered as signed out; one while nothing
    /// waits wakes the next wait.
    pub async fn signed_out(&self) {
        self.0.signed_out.notified().await;
    }

    /// Seeds the kept visitor ID at launch from disk, skipping a serial fetch.
    pub fn seed_visitor(&self, id: String) {
        if !usable_visitor(&id) {
            return;
        }
        let mut state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.id.get_or_insert(id);
    }

    /// Drops the kept visitor ID and bumps its generation on account switches.
    pub fn clear_visitor(&self) {
        let mut state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.id = None;
        state.generation = state.generation.wrapping_add(1);
        drop(state);
        self.remove_visitor_async();
    }

    /// Current cached visitor ID and its generation, without hitting the network.
    fn cached_visitor(&self) -> (Option<String>, u64) {
        let state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        (state.id.clone(), state.generation)
    }

    /// Keeps a visitor ID harvested from a response when none is held and generation matches.
    fn adopt_visitor(&self, id: &str, expected_generation: u64) -> bool {
        if !usable_visitor(id) {
            return false;
        }
        let mut state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.id.is_none() && state.generation == expected_generation {
            state.id = Some(id.to_owned());
            true
        } else {
            false
        }
    }

    /// Runs `write` under the visitor I/O lock only if `generation` is still current.
    fn write_visitor_if_current(&self, id: &str, generation: u64, write: impl FnOnce(&str)) {
        let _io = self
            .0
            .visitor_io
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = state.generation == generation && state.id.as_deref() == Some(id);
        drop(state);
        if current {
            write(id);
        }
    }

    /// Runs `remove` under the visitor I/O lock if no newer visitor ID has been kept since.
    fn remove_visitor_if_empty(&self, remove: impl FnOnce()) {
        let _io = self
            .0
            .visitor_io
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let empty = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .id
            .is_none();
        if empty {
            remove();
        }
    }

    /// Saves `visitor.txt` off the async worker while its generation still matches.
    fn save_visitor_async(&self, id: String, generation: u64) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let tube = self.clone();
        rt.spawn_blocking(move || {
            tube.write_visitor_if_current(&id, generation, crate::settings::save_visitor);
        });
    }

    /// Removes `visitor.txt` off the async worker while no replacement ID is held.
    fn remove_visitor_async(&self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let tube = self.clone();
        rt.spawn_blocking(move || {
            tube.remove_visitor_if_empty(crate::settings::remove_visitor);
        });
    }

    /// The visitor ID requests send, fetched once and kept; with `fresh`, a
    /// new one, kept only if none is.
    pub async fn visitor(&self, fresh: bool) -> Result<String, Error> {
        let kept = || {
            self.0
                .visitor
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .id
                .clone()
        };
        if !fresh && let Some(id) = kept() {
            return Ok(id);
        }
        let seen = self.0.fetches.load(Ordering::Relaxed);
        let mut failure = self.0.fetching.lock().await;
        if !fresh {
            if let Some(id) = kept() {
                return Ok(id);
            }
            // One that waited on a failed fetch fails with it.
            if let Some(e) = &*failure
                && self.0.fetches.load(Ordering::Relaxed) != seen
            {
                return Err(e.clone());
            }
        }
        let generation = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .generation;
        let result = fetch_visitor().await;
        self.0.fetches.fetch_add(1, Ordering::Relaxed);
        *failure = result.as_ref().err().cloned();
        if let Ok(id) = &result {
            let mut state = self
                .0
                .visitor
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.generation == generation && state.id.is_none() {
                state.id = Some(id.clone());
                drop(state);
                self.save_visitor_async(id.clone(), generation);
            }
        }
        result
    }

    /// Drops a visitor ID YouTube refused, so the next request fetches another.
    pub fn forget_visitor(&self, id: &str) {
        let mut state = self
            .0
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.id.as_deref() == Some(id) {
            state.id = None;
            state.generation = state.generation.wrapping_add(1);
            drop(state);
            self.remove_visitor_async();
        }
    }

    /// Waits out a pause in signed-in requests, saying whether there was one.
    async fn wait_for_turn(&self) -> bool {
        let until = self
            .0
            .refusals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .paused_until;
        let wait = until.map_or(Duration::ZERO, |u| {
            u.saturating_duration_since(Instant::now())
        });
        if wait.is_zero() {
            return false;
        }
        tokio::time::sleep(wait).await;
        true
    }

    fn answered(&self, refused: bool) {
        let mut refusals = self
            .0
            .refusals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        refusals.run = if refused {
            refusals.run.saturating_add(1)
        } else {
            0
        };
        let Some(pause) = refusal_pause(refusals.run) else {
            return;
        };
        let until = Instant::now() + pause;
        if refusals.paused_until.is_none_or(|u| u < until) {
            log::warn!("YouTube keeps refusing signed-in requests; pausing them for {pause:?}");
            refusals.paused_until = Some(until);
        }
    }
}

/// How requests are sent: signed in or not, with which locale and retry policy.
#[derive(Clone)]
pub struct Query {
    tube: InnerTube,
    signed_in: bool,
    field_mask: Option<&'static str>,
    locale: Option<ContentLocale>,
    retries: u32,
    needs_visitor: bool,
    watches_session: bool,
    /// Signs in as the pinned account rather than whichever is stored.
    pin: Option<Pin>,
}

/// A sign-in as it was, so an edit made under it finishes under that account.
#[derive(Clone)]
pub(in crate::api) struct Pin(Option<Arc<Login>>);

impl Query {
    /// Sends the sign-in cookie, should there be one.
    pub fn signed_in(mut self) -> Self {
        self.signed_in = match &self.pin {
            Some(Pin(login)) => login.is_some(),
            None => self.tube.has_login(),
        };
        self
    }

    pub(in crate::api) fn signing_in_as(mut self, pin: Option<Pin>) -> Self {
        self.pin = pin;
        self
    }

    /// The login to sign with, and whether it's the one stored.
    fn login(&self) -> Option<(Arc<Login>, bool)> {
        if !self.signed_in {
            return None;
        }
        match &self.pin {
            Some(Pin(pin)) => pin.as_ref().map(|pin| self.tube.signing_as(pin)),
            None => self.tube.login().map(|login| (login, true)),
        }
    }

    pub fn is_signed_in(&self) -> bool {
        self.signed_in
    }

    /// `fetch` as the account sees it, then signed out should that fail, so
    /// public pages still open on a stale cookie.
    pub async fn as_user<T, F>(&self, fetch: impl Fn(Query) -> F) -> Result<T, String>
    where
        F: Future<Output = Result<T, String>>,
    {
        let user = self.clone().signed_in();
        match fetch(user.clone()).await {
            Err(e) if user.signed_in => fetch(Query {
                signed_in: false,
                ..user
            })
            .await
            .map_err(|_| e),
            result => result,
        }
    }

    /// Asks YouTube to answer with these fields alone, a fraction of the whole.
    pub fn field_mask(mut self, mask: &'static str) -> Self {
        self.field_mask = Some(mask);
        self
    }

    /// Overrides the content language and region for this request.
    pub fn locale(mut self, locale: ContentLocale) -> Self {
        self.locale = Some(locale);
        self
    }

    /// Sends once without retrying transient errors.
    pub fn no_retries(mut self) -> Self {
        self.retries = 0;
        self
    }

    /// Lets the request omit `visitorData` if none is held and harvest it from the reply.
    pub fn without_visitor(mut self) -> Self {
        self.needs_visitor = false;
        self
    }

    /// Skips sign-out alerts and refusal pauses while still taking renewed cookies.
    pub fn no_session_watch(mut self) -> Self {
        self.watches_session = false;
        self
    }

    /// The effective locale this query will send.
    pub fn resolved_locale(&self) -> ContentLocale {
        self.locale
            .clone()
            .unwrap_or_else(|| self.tube.current_locale())
    }

    /// Fixes today's locale, so a change mid-flight can't ask in one and parse in another.
    pub fn pinned(&self) -> Self {
        self.clone().locale(self.resolved_locale())
    }

    /// The effective YouTube `hl` code for parsing this query's response.
    pub fn hl(&self) -> String {
        self.resolved_locale().hl().to_owned()
    }

    pub async fn browse(&self, id: &str, params: Option<&str>) -> Result<String, Error> {
        self.browse_with_form(id, params, None).await
    }

    /// Browse with optional `params` and `formData`, harvesting visitor data if missing.
    pub async fn browse_with_form(
        &self,
        id: &str,
        params: Option<&str>,
        form_data: Option<Value>,
    ) -> Result<String, Error> {
        let mut body = json!({ "browseId": id });
        if let Some(params) = params {
            body["params"] = params.into();
        }
        if let Some(form) = form_data {
            body["formData"] = form;
        }
        self.clone().without_visitor().post("browse", body).await
    }

    /// A list's next part, from `endpoint`, `browse` or `search`.
    pub async fn continuation(&self, endpoint: &str, token: &str) -> Result<String, Error> {
        self.clone()
            .without_visitor()
            .post(endpoint, json!({ "continuation": token }))
            .await
    }

    pub async fn post(&self, endpoint: &str, body: Value) -> Result<String, Error> {
        self.post_as(REMIX, endpoint, body).await
    }

    pub async fn post_as(
        &self,
        client: Client,
        endpoint: &str,
        mut body: Value,
    ) -> Result<String, Error> {
        // Signed-in calls already carry cookies, so don't stall on a serial visitor fetch.
        let (visitor, visitor_gen) = if self.needs_visitor && !self.signed_in {
            (Some(self.tube.visitor(false).await?), None)
        } else if self.login().is_none_or(|(_, stored)| stored) {
            let (id, generation) = self.tube.cached_visitor();
            (id, Some(generation))
        } else {
            // Another account's now, so neither sends nor takes its visitor.
            (None, None)
        };
        let locale = self.resolved_locale();
        let mut client_ctx = json!({
            "clientName": client.name,
            "clientVersion": client.version(),
            "hl": locale.hl(),
        });
        if let Some(gl) = locale.gl() {
            client_ctx["gl"] = gl.into();
        }
        if let Some(ref visitor) = visitor {
            client_ctx["visitorData"] = visitor.as_str().into();
        }
        body["context"] = json!({ "client": client_ctx });
        let raw = body.to_string();
        let (payload, gzipped) = match crate::http::gzip_body(raw.as_bytes()) {
            Some(gz) => (gz, true),
            None => (raw.into_bytes(), false),
        };
        let mut attempt = 0;
        loop {
            // A pinned login no longer stored leaves the current account's watch alone.
            let watched = self.watches_session && self.login().is_some_and(|(_, stored)| stored);
            let paused = watched && self.tube.wait_for_turn().await;
            // Signed each attempt, as the hash carries the time.
            let login = self.login().map(|(login, _)| login);
            let result = self
                .send(
                    client,
                    endpoint,
                    visitor.as_deref(),
                    &payload,
                    gzipped,
                    login.as_deref(),
                )
                .await;
            if result.is_ok() && client.id == REMIX.id {
                version::check_if_due();
            }
            let refused = matches!(&result, Err(e) if e.stray_refusal());
            if watched && !matches!(result, Err(Error::Failed(_))) {
                self.tube.answered(refused);
            }
            if let Ok(text) = &result {
                if login.is_some() && answered_signed_out(text) {
                    if watched {
                        log::warn!("YouTube answered a signed-in request as signed out");
                        self.tube.0.signed_out.notify_one();
                    }
                } else if visitor.is_none()
                    && let Some(generation) = visitor_gen
                    && let Some(harvested) = extract_visitor(text)
                    && self.tube.adopt_visitor(&harvested, generation)
                {
                    self.tube.save_visitor_async(harvested, generation);
                }
            }
            // Refused again after a pause: fail rather than hold the caller through another.
            let again = matches!(&result, Err(e) if e.retries()) && !(paused && refused);
            if !again || attempt >= self.retries {
                return result;
            }
            tokio::time::sleep(Duration::from_secs(3u64.pow(attempt))).await;
            attempt += 1;
        }
    }

    async fn send(
        &self,
        client: Client,
        endpoint: &str,
        visitor: Option<&str>,
        body: &[u8],
        gzipped: bool,
        login: Option<&Login>,
    ) -> Result<String, Error> {
        let mut request = request(client, endpoint)
            .header("X-Origin", client.origin)
            .header("X-YouTube-Client-Name", client.id)
            .header("X-YouTube-Client-Version", client.version())
            .body(body.to_vec());
        if gzipped {
            request = request.header(CONTENT_ENCODING, "gzip");
        }
        if let Some(visitor) = visitor {
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        if let Some(mask) = self.field_mask {
            request = request.header("X-Goog-FieldMask", mask);
        }
        if let Some(login) = login {
            request = login.sign(request, client.origin);
        }
        let response = request.send().await.map_err(Error::request)?;
        // Only youtube.com sets its cookies, whatever a redirect reached.
        if let Some(login) = login
            && crate::http::within(response.url(), &["youtube.com"])
        {
            self.tube.take_cookies(&login.cookie, response.headers());
        }
        let status = response.status();
        let text = crate::http::read_text(response, BODY_LIMIT).await?;
        if status.is_success() {
            Ok(text)
        } else {
            Err(Error::Status(status.as_u16(), error_message(&text)))
        }
    }
}

/// A post to `endpoint` with the headers every request carries.
fn request(client: Client, endpoint: &str) -> reqwest::RequestBuilder {
    crate::http::client()
        .post(format!(
            "{}/youtubei/v1/{endpoint}?prettyPrint=false",
            client.origin
        ))
        .header(USER_AGENT, WEB_USER_AGENT)
        .header(CONTENT_TYPE, "application/json")
        .header("Origin", client.origin)
}

/// The message of an error answer, as `{"error":{"message":..}}`.
fn error_message(text: &str) -> String {
    #[derive(serde::Deserialize)]
    struct Answer {
        error: Message,
    }
    #[derive(serde::Deserialize)]
    struct Message {
        message: String,
    }
    serde_json::from_str::<Answer>(text).map_or_else(|_| String::new(), |a| a.error.message)
}

/// Sent as a header with every request, so it must be one.
fn usable_visitor(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-%=".contains(&b))
}

/// Pulls a quoted `"visitorData"` value straight from JSON or HTML without parsing it.
fn extract_visitor(text: &str) -> Option<String> {
    auth::quoted(text, "\"visitorData\":\"")
        .filter(|id| usable_visitor(id))
        .map(str::to_owned)
}

/// From the small `visitor_id` answer, or YouTube's home page should it come
/// in another shape; never after a refusal, as the page would be refused too
/// and repeated loads lead to google.com/sorry.
async fn fetch_visitor() -> Result<String, Error> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Answer {
        response_context: Context,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Context {
        visitor_data: String,
    }
    let body = json!({ "context": { "client": {
        "clientName": REMIX.name,
        "clientVersion": REMIX.version(),
    }}});
    let response = request(REMIX, "visitor_id")
        .header(COOKIE, "SOCS=CAISAiAD")
        .header("X-Goog-FieldMask", "responseContext.visitorData")
        .body(body.to_string())
        .send()
        .await
        .map_err(Error::request)?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::Status(
            status.as_u16(),
            "the visitor ID was refused".into(),
        ));
    }
    let text = crate::http::read_text(response, BODY_LIMIT).await?;
    if let Ok(answer) = serde_json::from_str::<Answer>(&text)
        && usable_visitor(&answer.response_context.visitor_data)
    {
        return Ok(answer.response_context.visitor_data);
    }
    log::warn!("the visitor_id endpoint answered in another shape; trying the home page");
    let html = crate::http::text(home_page(), "YouTube Music's page").await?;
    version::learn(version::find(html.as_bytes()));
    extract_visitor(&html).ok_or_else(|| Error::Failed("YouTube gave no visitor ID".into()))
}

/// YouTube Music's home page, signed out.
fn home_page() -> reqwest::RequestBuilder {
    crate::http::client()
        .get(format!("{}/", REMIX.origin))
        .header(USER_AGENT, WEB_USER_AGENT)
        // A dismissed consent banner's, so Europe gets the page.
        .header(COOKIE, "SOCS=CAISAiAD")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_only_after_a_run_of_refusals() {
        assert_eq!(
            refusal_pause(REFUSAL_RUN - 1),
            None,
            "stray ones only retry"
        );
        assert_eq!(refusal_pause(REFUSAL_RUN), Some(Duration::from_secs(5)));
        assert_eq!(
            refusal_pause(REFUSAL_RUN + 1),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            refusal_pause(u32::MAX),
            Some(Duration::from_secs(40)),
            "capped"
        );
    }

    #[test]
    fn retries_refusals_not_for_want_of_permission() {
        let status = |code, msg: &str| Error::Status(code, msg.to_owned());
        assert!(status(403, "").retries());
        assert!(status(403, "Request refused").stray_refusal());
        let denied = status(403, "The caller does not have permission");
        assert!(!denied.retries() && !denied.stray_refusal());
        assert!(!status(404, "").retries());
        assert!(!status(400, "").retries());
        assert!(status(503, "").retries() && status(429, "").retries());
        assert!(!Error::Failed("offline".into()).retries());
    }

    #[test]
    fn reads_error_messages() {
        let answer = r#"{"error":{"code":403,"message":"The caller does not have permission","status":"PERMISSION_DENIED"}}"#;
        assert_eq!(error_message(answer), "The caller does not have permission");
        assert_eq!(error_message("<html>"), "");
    }

    #[test]
    fn takes_only_header_safe_visitor_ids() {
        assert!(usable_visitor("CgtZbW9fVm5kZDRrNCiA%3D%3D"));
        assert!(!usable_visitor(""));
        assert!(!usable_visitor("a\r\nb"));
    }

    #[test]
    fn harvests_visitor_id_with_generation_guard() {
        let dir = std::env::temp_dir().join(format!("lily-visitor-gen-{}", std::process::id()));
        let tube = InnerTube::new(&dir);
        let (initial, gen0) = tube.cached_visitor();
        assert_eq!(initial, None);
        assert!(!tube.adopt_visitor("bad\r\nid", gen0));
        assert!(tube.adopt_visitor("harvested_1", gen0));
        assert_eq!(tube.cached_visitor().0.as_deref(), Some("harvested_1"));
        assert!(
            !tube.adopt_visitor("harvested_2", gen0),
            "keeps the first valid ID"
        );

        tube.clear_visitor();
        let (after_clear, gen1) = tube.cached_visitor();
        assert_eq!(after_clear, None);
        assert_ne!(gen0, gen1);
        assert!(
            !tube.adopt_visitor("stale_id", gen0),
            "earlier generation ignored"
        );
        assert!(tube.adopt_visitor("fresh_id", gen1));
        assert_eq!(tube.cached_visitor().0.as_deref(), Some("fresh_id"));

        tube.forget_visitor("fresh_id");
        assert_eq!(tube.cached_visitor().0, None);
        assert!(!tube.adopt_visitor("stale_again", gen1));
    }

    #[test]
    fn visitor_disk_persistence_honours_generation_and_forget() {
        let dir = std::env::temp_dir().join(format!("lily-visitor-disk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("visitor.txt");
        let write = |id: &str| std::fs::write(&file, id).unwrap();
        let remove = || {
            let _ = std::fs::remove_file(&file);
        };

        let tube = InnerTube::new(&dir);
        let (_, gen0) = tube.cached_visitor();
        assert!(tube.adopt_visitor("visitor_a", gen0));
        tube.write_visitor_if_current("visitor_a", gen0, write);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "visitor_a");

        // Signing out / clearing bumps the generation so a late write can't resurrect it.
        tube.clear_visitor();
        tube.remove_visitor_if_empty(remove);
        assert!(!file.exists());
        tube.write_visitor_if_current("visitor_a", gen0, write);
        assert!(
            !file.exists(),
            "stale generation must not resurrect visitor.txt"
        );

        // Forgetting a refused visitor removes it from disk too.
        let (_, gen1) = tube.cached_visitor();
        assert!(tube.adopt_visitor("visitor_b", gen1));
        tube.write_visitor_if_current("visitor_b", gen1, write);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "visitor_b");
        tube.forget_visitor("visitor_b");
        tube.remove_visitor_if_empty(remove);
        assert!(!file.exists());

        // A queued remove must not wipe out a replacement ID adopted since.
        let (_, gen2) = tube.cached_visitor();
        assert!(tube.adopt_visitor("visitor_c", gen2));
        tube.write_visitor_if_current("visitor_c", gen2, write);
        tube.remove_visitor_if_empty(remove);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "visitor_c");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_visitor_from_response_context() {
        let ok = r#"{"responseContext":{"visitorData":"CgtZbW9f%3D%3D"},"contents":{}}"#;
        assert_eq!(extract_visitor(ok).as_deref(), Some("CgtZbW9f%3D%3D"));
        // Leading scan skips parsing the rest of the body.
        let truncated =
            r#"{"responseContext":{"visitorData":"CgtAbc_1-2%3D"},"contents":{not json"#;
        assert_eq!(extract_visitor(truncated).as_deref(), Some("CgtAbc_1-2%3D"));
        let html = r#"<script>ytcfg.set({"visitorData":"CgtHtml99%3D"});</script>"#;
        assert_eq!(extract_visitor(html).as_deref(), Some("CgtHtml99%3D"));
        let bad = r#"{"responseContext":{"visitorData":"a\r\nb"}}"#;
        assert_eq!(extract_visitor(bad), None);
        let empty = r#"{"responseContext":{"visitorData":""}}"#;
        assert_eq!(extract_visitor(empty), None);
        assert_eq!(extract_visitor("{}"), None);
    }

    #[test]
    fn content_locale_validates_hl_and_gl() {
        assert_eq!(ContentLocale::ENGLISH.hl(), "en");
        assert_eq!(ContentLocale::ENGLISH.gl(), None);
        let ja_jp = ContentLocale::new(Some("ja".into()), Some("JP".into()));
        assert_eq!(ja_jp.hl(), "ja");
        assert_eq!(ja_jp.gl(), Some("JP"));
        let invalid = ContentLocale::new(Some("xx".into()), Some("ZZ".into()));
        assert_eq!(invalid.hl(), i18n::youtube_language());
        assert_eq!(invalid.gl(), None);
        assert_eq!(i18n::youtube_language_for("zh-Hans"), "zh-Hans");
        assert_eq!(i18n::youtube_language_for("es"), "es-419");
        assert!(!i18n::content_language_name("ja").is_empty());
        assert!(!i18n::content_region_name("JP").is_empty());
    }

    #[test]
    fn no_session_watch_disables_watching_without_dropping_flags() {
        let dir = std::env::temp_dir().join(format!("lily-watch-flag-{}", std::process::id()));
        let tube = InnerTube::new(&dir);
        let q = tube.query();
        assert!(q.watches_session);
        let jp = ContentLocale::new(Some("ja".into()), Some("JP".into()));
        let q = q
            .field_mask("contents")
            .locale(jp)
            .no_retries()
            .without_visitor();
        let unwatched = q.no_session_watch();
        assert!(!unwatched.watches_session);
        assert_eq!(unwatched.field_mask, Some("contents"));
        assert_eq!(unwatched.resolved_locale().gl(), Some("JP"));
        assert_eq!(unwatched.retries, 0);
        assert!(!unwatched.needs_visitor && !unwatched.signed_in);
    }

    #[test]
    fn a_pinned_query_keeps_its_account_through_a_switch() {
        let dir = std::env::temp_dir().join(format!("lily-pin-{}", std::process::id()));
        let tube = InnerTube::new(&dir);
        let login = |cookie: &str| serde_json::from_str::<Login>(cookie).unwrap();
        tube.0
            .store
            .set(Some(login(r#"{"cookie":"SID=a; SAPISID=one"}"#)));
        let pin = tube.pin(None);
        let signed = |pin: &Pin| {
            let q = tube.query().signing_in_as(Some(pin.clone())).signed_in();
            q.login()
                .map(|(login, stored)| (login.cookie.clone(), stored))
        };

        // Renewed cookies of the same account are taken up.
        tube.0
            .store
            .set(Some(login(r#"{"cookie":"SID=b; SAPISID=one"}"#)));
        assert_eq!(signed(&pin), Some(("SID=b; SAPISID=one".into(), true)));
        let pin = tube.pin(Some(&pin));

        // Signed out or in as another, it keeps its own and isn't watched.
        tube.0.store.set(None);
        assert_eq!(signed(&pin), Some(("SID=b; SAPISID=one".into(), false)));
        tube.0.store.set(Some(login(r#"{"cookie":"SAPISID=two"}"#)));
        assert_eq!(signed(&pin), Some(("SID=b; SAPISID=one".into(), false)));
        assert_eq!(
            signed(&tube.pin(Some(&pin))).unwrap().0,
            "SID=b; SAPISID=one"
        );
        assert_eq!(signed(&Pin(None)), None, "pinned signed out");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
