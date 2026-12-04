//! YouTube Music's InnerTube API, asked as its web player asks it.

mod auth;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use reqwest::header::{CONTENT_TYPE, COOKIE, HeaderMap, SET_COOKIE, USER_AGENT};
use serde_json::{Value, json};

use auth::{Login, Store};
pub use auth::{answered_signed_out, logged_in};

use crate::{http::FetchError, streams::premium::WEB_USER_AGENT};

/// A web client YouTube answers pages to.
#[derive(Clone, Copy)]
pub struct Client {
    name: &'static str,
    id: &'static str,
    version: &'static str,
    origin: &'static str,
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

const RETRIES: u32 = 2;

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
            Error::Failed(e) => f.write_str(&e.message),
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

struct Inner {
    store: Store,
    refusals: Mutex<Refusals>,
    /// Woken by a signed-in request answered as signed out.
    signed_out: tokio::sync::Notify,
    visitor: Mutex<Option<String>>,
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
            fetching: tokio::sync::Mutex::default(),
            fetches: AtomicU32::default(),
        }))
    }

    /// Requests sent signed out, without a set visitor ID.
    pub fn query(&self) -> Query {
        Query {
            tube: self.clone(),
            signed_in: false,
            visitor: None,
            field_mask: None,
        }
    }

    pub fn has_login(&self) -> bool {
        self.0.store.has_login()
    }

    pub fn cookie(&self) -> Option<String> {
        self.0.store.get().map(|login| login.cookie.clone())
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
        Ok(())
    }

    pub fn sign_out(&self) {
        self.0.store.set(None);
    }

    /// Whether YouTube still takes the stored cookie; a page load.
    pub async fn login_valid(&self) -> Result<bool, Error> {
        match self.0.store.get() {
            Some(login) => Ok(auth::session(login.cookie.clone()).await?.is_some()),
            None => Ok(false),
        }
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

    /// The visitor ID requests send, fetched once and kept; with `fresh`, a
    /// new one, kept only if none is.
    pub async fn visitor(&self, fresh: bool) -> Result<String, Error> {
        let kept = || self.0.visitor.lock().unwrap().clone();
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
        let result = fetch_visitor().await;
        self.0.fetches.fetch_add(1, Ordering::Relaxed);
        *failure = result.as_ref().err().cloned();
        if let Ok(id) = &result {
            self.0
                .visitor
                .lock()
                .unwrap()
                .get_or_insert_with(|| id.clone());
        }
        result
    }

    /// Drops a visitor ID YouTube refused, so the next request fetches another.
    pub fn forget_visitor(&self, id: &str) {
        let mut kept = self.0.visitor.lock().unwrap();
        if kept.as_deref() == Some(id) {
            *kept = None;
        }
    }

    /// Waits out a pause in signed-in requests, saying whether there was one.
    async fn wait_for_turn(&self) -> bool {
        let until = self.0.refusals.lock().unwrap().paused_until;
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
        let mut refusals = self.0.refusals.lock().unwrap();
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

/// How requests are sent: signed in or not, and with which visitor ID.
#[derive(Clone)]
pub struct Query {
    tube: InnerTube,
    signed_in: bool,
    visitor: Option<Arc<str>>,
    field_mask: Option<&'static str>,
}

impl Query {
    /// Sends the sign-in cookie, should there be one.
    pub fn signed_in(mut self) -> Self {
        self.signed_in = self.tube.has_login();
        self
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

    /// Sends `visitor` in place of the kept one.
    pub fn visitor(mut self, visitor: Option<&str>) -> Self {
        self.visitor = visitor.map(Arc::from);
        self
    }

    /// Asks YouTube to answer with these fields alone, a fraction of the whole.
    pub fn field_mask(mut self, mask: &'static str) -> Self {
        self.field_mask = Some(mask);
        self
    }

    pub async fn browse(&self, id: &str, params: Option<&str>) -> Result<String, Error> {
        let mut body = json!({ "browseId": id });
        if let Some(params) = params {
            body["params"] = params.into();
        }
        self.post("browse", body).await
    }

    /// A list's next part, from `endpoint`, `browse` or `search`.
    pub async fn continuation(&self, endpoint: &str, token: &str) -> Result<String, Error> {
        self.post(endpoint, json!({ "continuation": token })).await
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
        let visitor = match &self.visitor {
            Some(id) => id.to_string(),
            None => self.tube.visitor(false).await?,
        };
        // No `gl`, so YouTube goes by the IP address, refusing countries it doesn't serve.
        body["context"] = json!({ "client": {
            "clientName": client.name,
            "clientVersion": client.version,
            "hl": "en",
            "visitorData": visitor,
        }});
        let body = body.to_string();
        let mut attempt = 0;
        loop {
            let paused = self.signed_in && self.tube.wait_for_turn().await;
            // Signed each attempt, as the hash carries the time.
            let login = self.signed_in.then(|| self.tube.0.store.get()).flatten();
            let result = self
                .send(client, endpoint, &visitor, &body, login.as_deref())
                .await;
            let refused = matches!(&result, Err(e) if e.stray_refusal());
            if self.signed_in && !matches!(result, Err(Error::Failed(_))) {
                self.tube.answered(refused);
            }
            if login.is_some()
                && let Ok(text) = &result
                && answered_signed_out(text)
            {
                log::warn!("YouTube answered a signed-in request as signed out");
                self.tube.0.signed_out.notify_one();
            }
            // Refused again after a pause: fail rather than hold the caller through another.
            let again = matches!(&result, Err(e) if e.retries()) && !(paused && refused);
            if !again || attempt == RETRIES {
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
        visitor: &str,
        body: &str,
        login: Option<&Login>,
    ) -> Result<String, Error> {
        let mut request = request(client, endpoint)
            .header("X-Origin", client.origin)
            .header("X-YouTube-Client-Name", client.id)
            .header("X-YouTube-Client-Version", client.version)
            .header("X-Goog-Visitor-Id", visitor)
            .body(body.to_owned());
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
        let text = response.text().await.map_err(Error::request)?;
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
        "clientVersion": REMIX.version,
    }}});
    let response = request(REMIX, "visitor_id")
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
    let text = response.text().await.map_err(Error::request)?;
    if let Ok(answer) = serde_json::from_str::<Answer>(&text)
        && usable_visitor(&answer.response_context.visitor_data)
    {
        return Ok(answer.response_context.visitor_data);
    }
    log::warn!("the visitor_id endpoint answered in another shape; trying the home page");
    let page = crate::http::client()
        .get(format!("{}/", REMIX.origin))
        .header(USER_AGENT, WEB_USER_AGENT)
        // A dismissed consent banner's, so Europe gets the page.
        .header(COOKIE, "SOCS=CAISAiAD");
    let html = crate::http::text(page, "YouTube Music's page").await?;
    auth::quoted(&html, "\"visitorData\":\"")
        .filter(|id| usable_visitor(id))
        .map(str::to_owned)
        .ok_or_else(|| Error::Failed("YouTube gave no visitor ID".into()))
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
}
