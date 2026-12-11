//! The sign-in: the cookie, the login and channel it asks as, and its renewals.

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use reqwest::header::{COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};

use super::Error;
use crate::{
    platform::secret,
    streams::premium::{WEB_USER_AGENT, authorization, sapisid, unix_secs},
};

const FILE: &str = "sign-in.bin";
/// Before 0.2.1, as `{"auth_cookie": Login}`.
const OLD_FILE: &str = "rustypipe_cache.bin";

/// Essential YouTube and Google auth/consent cookies; drops tracking and preference bloat.
const ESSENTIAL_COOKIES: &[&str] = &[
    "SID",
    "HSID",
    "SSID",
    "APISID",
    "SAPISID",
    "__Secure-1PSID",
    "__Secure-3PSID",
    "__Secure-1PAPISID",
    "__Secure-3PAPISID",
    "__Secure-1PSIDTS",
    "__Secure-3PSIDTS",
    "__Secure-1PSIDCC",
    "__Secure-3PSIDCC",
    "LOGIN_INFO",
    "SOCS",
    "CONSENT",
    "SIDCC",
];
/// Cookies used to derive `Authorization` hashes.
const SESSION_COOKIES: &[&str] = &["SAPISID", "__Secure-1PAPISID", "__Secure-3PAPISID"];
/// Login-identifying cookies; at least one must remain after any `Set-Cookie` deletion.
const LOGIN_COOKIES: &[&str] = &["SAPISID", "__Secure-3PAPISID"];

/// Strips non-essential cookies from a `Cookie` header while never emptying a valid session.
pub fn prune_cookies(cookie: &str) -> String {
    let kept: Vec<(&str, &str)> = cookie
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .filter(|(name, _)| !name.is_empty() && ESSENTIAL_COOKIES.contains(name))
        .collect();
    if !kept.iter().any(|(name, _)| SESSION_COOKIES.contains(name)) {
        return cookie.to_owned();
    }
    kept.into_iter()
        .map(|(n, v)| format!("{n}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::api) struct Login {
    pub cookie: String,
    /// A brand channel's page ID.
    #[serde(alias = "account_syncid", skip_serializing_if = "Option::is_none")]
    channel_syncid: Option<String>,
    /// Which of the browser's logins it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_index: Option<String>,
}

impl Login {
    /// The first session's own identity, not a brand channel.
    pub fn is_primary(&self) -> bool {
        self.channel_syncid.is_none() && self.session_index.as_deref().is_none_or(|i| i == "0")
    }

    /// The same Google login and channel, whatever cookies were renewed since.
    pub fn same_account(&self, other: &Login) -> bool {
        sapisid(&self.cookie).is_some_and(|id| sapisid(&other.cookie) == Some(id))
            && self.channel_syncid == other.channel_syncid
            && self.session_index == other.session_index
    }

    /// Which browser login this session asks as, defaulting to `"0"`.
    pub fn auth_user(&self) -> &str {
        self.session_index.as_deref().unwrap_or("0")
    }

    // Builds the account headers attached to signed YouTube requests.
    fn auth_headers(&self, origin: &str) -> impl Iterator<Item = (&'static str, Cow<'_, str>)> {
        let auth = authorization(&self.cookie, origin, unix_secs());
        [
            Some((COOKIE.as_str(), Cow::Borrowed(self.cookie.as_str()))),
            auth.map(|a| ("Authorization", Cow::Owned(a))),
            Some(("X-Goog-AuthUser", Cow::Borrowed(self.auth_user()))),
            (self.channel_syncid.as_deref()).map(|p| ("X-Goog-PageId", Cow::Borrowed(p))),
        ]
        .into_iter()
        .flatten()
    }

    pub fn sign(&self, request: reqwest::RequestBuilder, origin: &str) -> reqwest::RequestBuilder {
        (self.auth_headers(origin)).fold(request, |r, (name, value)| r.header(name, &*value))
    }
}

/// The login, kept encrypted in the data folder.
pub(super) struct Store {
    path: PathBuf,
    /// Shared, so each signed-in request takes it without copying the cookie.
    login: RwLock<Option<Arc<Login>>>,
    /// One save at a time, so an older login never overwrites a newer one.
    saving: Mutex<()>,
    /// Since read or saved, so a file that failed to read is never written over.
    changed: AtomicBool,
}

impl Store {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(FILE);
        let login = match secret::read(&path) {
            Some(text) => serde_json::from_str::<Login>(&text).ok(),
            // Not over one that failed to read.
            None if !path.exists() => migrate(dir, &path),
            None => None,
        }
        .map(|mut login| {
            login.cookie = prune_cookies(&login.cookie);
            login
        });
        Self {
            path,
            login: RwLock::new(login.map(Arc::new)),
            saving: Mutex::default(),
            changed: AtomicBool::default(),
        }
    }

    pub fn get(&self) -> Option<Arc<Login>> {
        self.read().clone()
    }

    pub fn set(&self, login: Option<Login>) {
        let login = login.map(|mut login| {
            login.cookie = prune_cookies(&login.cookie);
            Arc::new(login)
        });
        *self.login.write().unwrap_or_else(PoisonError::into_inner) = login;
        self.changed.store(true, Ordering::Relaxed);
        self.save();
    }

    /// Writes the login, should it have changed.
    pub fn save(&self) {
        let _one = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.changed.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Err(e) = save(&self.path, self.get().as_deref()) {
            log::warn!("could not save the sign-in: {e}");
            self.changed.store(true, Ordering::Relaxed);
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Option<Arc<Login>>> {
        self.login.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn has_login(&self) -> bool {
        self.read().is_some()
    }

    pub fn is_primary(&self) -> bool {
        self.read().as_deref().is_some_and(Login::is_primary)
    }

    /// Takes in `Set-Cookie` values answered to a request that sent `sent`,
    /// unless the login has changed since.
    pub fn take_cookies<'a>(
        &self,
        sent: &str,
        set_cookie: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        let Some(login) = sapisid(sent) else {
            return false;
        };
        let mut stored = self.login.write().unwrap_or_else(PoisonError::into_inner);
        let Some(stored) = stored
            .as_mut()
            .filter(|s| sapisid(&s.cookie) == Some(login))
        else {
            return false;
        };
        match merge_set_cookies(&stored.cookie, set_cookie) {
            Some(cookie) => {
                Arc::make_mut(stored).cookie = cookie;
                self.changed.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }
}

fn save(path: &Path, login: Option<&Login>) -> std::io::Result<()> {
    match login {
        Some(login) => secret::write(path, &serde_json::to_string(login)?),
        None => {
            // An older version's copy would sign back in.
            let _ = std::fs::remove_file(path.with_file_name(OLD_FILE));
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        }
    }
}

/// Moves an older version's sign-in to `path`, leaving it should that fail.
fn migrate(dir: &Path, path: &Path) -> Option<Login> {
    #[derive(Deserialize)]
    struct Old {
        auth_cookie: Option<Login>,
    }
    let old = dir.join(OLD_FILE);
    let login = serde_json::from_str::<Old>(&secret::read(&old)?)
        .ok()?
        .auth_cookie;
    if save(path, login.as_ref()).is_ok() {
        let _ = std::fs::remove_file(old);
    }
    login
}

/// The text between `key` and the next quote.
pub(super) fn quoted<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let start = text.find(key)? + key.len();
    Some(&text[start..start + text[start..].find('"')?])
}

/// Which login and channel `cookie` asks as, from YouTube's page; `None` if no one.
pub(super) async fn session(cookie: String) -> Result<Option<Login>, Error> {
    let request = crate::http::client()
        .get("https://www.youtube.com/results?search_query=")
        .header(USER_AGENT, WEB_USER_AGENT)
        .header(COOKIE, &cookie);
    let fail = |e: crate::http::FetchError| Error::Failed(format!("the sign-in check: {e}").into());
    let unexpected = || Error::Failed("YouTube's page has changed".into());
    let response = (request.send().await)
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| fail(e.into()))?;
    // A redirect elsewhere drops the cookie, so its page can't say.
    if response.url().host_str() != Some("www.youtube.com") {
        return Err(unexpected());
    }
    let html = crate::http::read_text(response, 16 << 20)
        .await
        .map_err(fail)?;
    if !html.contains("\"USER_SESSION_ID\":\"") {
        // Only a page saying so signs out, not a consent page or a renamed key.
        let signed_out = html.contains("\"LOGGED_IN\":false");
        return if signed_out {
            Ok(None)
        } else {
            Err(unexpected())
        };
    }
    // "channel||user" for a brand channel, "user||" for the login's own.
    let (first, second) = quoted(&html, "\"datasyncId\":\"")
        .and_then(|id| id.split_once("||"))
        .ok_or_else(unexpected)?;
    let session_index = quoted(&html, "\"SESSION_INDEX\":\"")
        .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(unexpected)?;
    let channel_syncid = match second {
        "" => None,
        _ if !first.is_empty() && crate::api::id_chars(first) => Some(first.to_owned()),
        // Never the login's own in place of its channel.
        _ => return Err(unexpected()),
    };
    Ok(Some(Login {
        cookie,
        channel_syncid,
        session_index: Some(session_index.to_owned()),
    }))
}

/// A `Cookie` header's value, pasted or from a Netscape cookie file's
/// youtube.com-wide cookies.
pub(super) fn cookie_header(text: &str) -> Result<String, Error> {
    let cookie = if text.contains('\t') {
        let mut pairs = Vec::new();
        for line in text.lines() {
            // Not the end: an empty value leaves a trailing tab.
            let line = line.trim_start();
            let line = match line.strip_prefix("#HttpOnly_") {
                Some(line) => line,
                None if line.is_empty() || line.starts_with('#') => continue,
                None => line,
            };
            let fields: Vec<&str> = line.split('\t').collect();
            let [domain, subdomains, path, _secure, _expires, name, value] = fields[..] else {
                return Err(Error::Failed("that isn't a cookie file".into()));
            };
            if domain == ".youtube.com" && subdomains.eq_ignore_ascii_case("true") && path == "/" {
                pairs.push(format!("{name}={value}"));
            }
        }
        pairs.join("; ")
    } else {
        let text = text.trim();
        // HTTP/2 copies it lower case.
        let named = text
            .get(..7)
            .is_some_and(|n| n.eq_ignore_ascii_case("cookie:"));
        text[if named { 7 } else { 0 }..].trim().to_owned()
    };
    if cookie.is_empty() {
        return Err(Error::Failed("no YouTube cookies".into()));
    }
    Ok(prune_cookies(&cookie))
}

/// `cookie` pruned to essential names with youtube.com-wide updates and safe
/// non-login deletions applied, or `None` if nothing changes.
fn merge_set_cookies<'s>(
    cookie: &str,
    set_cookie: impl IntoIterator<Item = &'s str>,
) -> Option<String> {
    let this_year = time::OffsetDateTime::now_utc().year();
    let existing: Vec<(&str, &str)> = cookie
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .collect();
    let mut jar: Vec<(&str, &str)> = existing
        .iter()
        .copied()
        .filter(|(n, _)| ESSENTIAL_COOKIES.contains(n))
        .collect();
    let mut changed = jar.len() != existing.len();
    for line in set_cookie {
        let mut attrs = line.split(';').map(|a| {
            let a = a.trim();
            a.split_once('=').unwrap_or((a, ""))
        });
        let Some((name, value)) = attrs.next() else {
            continue;
        };
        let mut domain_wide = false;
        let mut deleted = value.is_empty();
        for (key, v) in attrs {
            if key.eq_ignore_ascii_case("domain") {
                domain_wide = v
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case("youtube.com");
            } else if key.eq_ignore_ascii_case("max-age") {
                deleted |= v.parse::<i64>().is_ok_and(|s| s <= 0);
            } else if key.eq_ignore_ascii_case("expires") {
                // Google deletes with a date in 1970, so the year is enough.
                deleted |= v
                    .split(|c: char| !c.is_ascii_digit())
                    .find(|t| t.len() == 4)
                    .and_then(|y| y.parse::<i32>().ok())
                    .is_some_and(|y| y < this_year);
            }
        }
        if name.is_empty() || !domain_wide || !ESSENTIAL_COOKIES.contains(&name) {
            continue;
        }
        if deleted {
            let remaining: Vec<(&str, &str)> =
                jar.iter().copied().filter(|(n, _)| *n != name).collect();
            // Never drop the last login cookie so only explicit sign-out ends a session.
            if remaining.len() != jar.len()
                && remaining.iter().any(|(n, _)| LOGIN_COOKIES.contains(n))
            {
                jar = remaining;
                changed = true;
            }
            continue;
        }
        match jar.iter_mut().find(|(n, _)| *n == name) {
            Some((_, v)) if *v == value => {}
            Some((_, v)) => {
                *v = value;
                changed = true;
            }
            None => {
                jar.push((name, value));
                changed = true;
            }
        }
    }
    changed.then(|| {
        jar.iter()
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    })
}

/// Whether an answer was served signed out, as one to an ended session is.
pub fn answered_signed_out(body: &str) -> bool {
    body.contains(r#""key":"logged_in","value":"0""#)
}

/// Whether an answer was served signed in, so the account's state in it counts.
pub fn logged_in(body: &str) -> bool {
    body.contains(r#""key":"logged_in","value":"1""#)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_answers_served_signed_out() {
        let context = |logged_in| {
            format!(
                r#"{{"responseContext":{{"serviceTrackingParams":[{{"service":"GFEEDBACK",
                "params":[{{"key":"browse_id","value":"FEmusic_home"}},
                {{"key":"logged_in","value":"{logged_in}"}}]}}]}}}}"#
            )
        };
        assert!(answered_signed_out(&context("0")) && !logged_in(&context("0")));
        assert!(!answered_signed_out(&context("1")) && logged_in(&context("1")));
        assert!(!answered_signed_out("{}") && !logged_in("{}"));
    }

    #[test]
    fn merge_set_cookies_prunes_and_allows_non_login_deletions_only() {
        let cookie = "PREF=bloat; SID=a; __Secure-1PSIDTS=old; SAPISID=s";
        let merged = merge_set_cookies(
            cookie,
            [
                "__Secure-1PSIDTS=new; Domain=.youtube.com; Path=/; Secure; HttpOnly",
                "SIDCC=c; expires=Fri, 19-Nov-2099 10:00:00 GMT; path=/; domain=youtube.com",
                "SID=EXPIRED; Domain=.youtube.com; Expires=Thu, 01-Jan-1970 00:00:10 GMT",
                "SAPISID=gone; Domain=.youtube.com; Max-Age=0",
                "YSC=host-only; Path=/",
                "PREF=other; Domain=.youtube.com",
                "NID=z; Domain=.google.com",
            ],
        );
        assert_eq!(
            merged.as_deref(),
            Some("__Secure-1PSIDTS=new; SAPISID=s; SIDCC=c"),
            "non-essential bloat and expired SID drop while the last SAPISID stays"
        );
        let clean = "SID=a; __Secure-1PSIDTS=old; SAPISID=s";
        assert_eq!(
            merge_set_cookies(clean, ["SID=a; Domain=.youtube.com"]),
            None,
            "nothing changed"
        );
        assert_eq!(
            merge_set_cookies(clean, ["__Secure-1PSIDTS=; Domain=.youtube.com; Max-Age=0"])
                .as_deref(),
            Some("SID=a; SAPISID=s"),
            "non-login token deletions apply"
        );
        assert_eq!(
            merge_set_cookies(clean, ["SAPISID=; Domain=.youtube.com"]),
            None,
            "refuses to drop the last login cookie"
        );
        let dual = "SAPISID=s; __Secure-3PAPISID=t";
        assert_eq!(
            merge_set_cookies(dual, ["SAPISID=; Domain=.youtube.com; Max-Age=0"]).as_deref(),
            Some("__Secure-3PAPISID=t"),
            "dropping one login cookie is allowed while another remains"
        );
    }

    #[test]
    fn prunes_non_essential_cookies_preserving_session() {
        let bloated = "VISITOR_INFO1_LIVE=xyz; SID=a; PREF=f4=4000000; SAPISID=s; YSC=1; SOCS=ok";
        assert_eq!(prune_cookies(bloated), "SID=a; SAPISID=s; SOCS=ok");
        assert_eq!(
            prune_cookies("PREF=1; __Secure-1PAPISID=p; YSC=2"),
            "__Secure-1PAPISID=p"
        );
    }

    #[test]
    fn pruned_falls_back_when_no_session_cookies() {
        let weird = "SID=a; PREF=keep_me";
        assert_eq!(prune_cookies(weird), weird);
    }

    #[test]
    fn reads_pasted_cookies_and_cookie_files() {
        assert_eq!(
            cookie_header(" Cookie: SID=a; HSID=b ").unwrap(),
            "SID=a; HSID=b"
        );
        let file = "# Netscape HTTP Cookie File\n\
            .youtube.com\tTRUE\t/\tTRUE\t0\tSID\ta\n\
            #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t0\tHSID\tb\n\
            music.youtube.com\tFALSE\t/\tTRUE\t0\tYSC\tc\n\
            .google.com\tTRUE\t/\tTRUE\t0\tNID\td\n";
        assert_eq!(cookie_header(file).unwrap(), "SID=a; HSID=b");
        assert_eq!(
            cookie_header(".youtube.com\tTRUE\t/\tTRUE\t0\tPREF\t\r\n").unwrap(),
            "PREF=",
            "an empty value"
        );
        assert_eq!(cookie_header("cookie: SID=a").unwrap(), "SID=a");
        assert!(cookie_header("a\tb").is_err(), "too few fields");
        assert!(cookie_header("  ").is_err());
    }

    #[test]
    fn tells_the_primary_identity_from_others() {
        let login = |channel: Option<&str>, index: Option<&str>| Login {
            cookie: String::new(),
            channel_syncid: channel.map(str::to_owned),
            session_index: index.map(str::to_owned),
        };
        assert!(login(None, None).is_primary());
        assert!(login(None, Some("0")).is_primary());
        assert!(
            !login(None, Some("1")).is_primary(),
            "another login in the jar"
        );
        assert!(!login(Some("x"), Some("0")).is_primary(), "a brand channel");

        let signed = |cookie: &str, channel: Option<&str>| Login {
            cookie: cookie.into(),
            ..login(channel, Some("0"))
        };
        let first = signed("SID=a; SAPISID=one", None);
        assert!(
            first.same_account(&signed("SID=b; SAPISID=one", None)),
            "renewed"
        );
        assert!(!first.same_account(&signed("SAPISID=two", None)));
        assert!(
            !first.same_account(&signed("SAPISID=one", Some("x"))),
            "a brand channel"
        );
        assert!(
            !login(None, None).same_account(&login(None, None)),
            "no login named"
        );
    }

    #[test]
    fn keeps_an_older_versions_sign_in() {
        let dir = std::env::temp_dir().join(format!("lily-sign-in-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        secret::write(
            &dir.join(OLD_FILE),
            r#"{"clients":{},"auth_cookie":{"cookie":"SAPISID=a","account_syncid":"page","session_index":"0"}}"#,
        )
        .unwrap();
        let store = Store::load(&dir);
        let login = store.get().expect("moved across");
        assert_eq!(login.cookie, "SAPISID=a");
        assert!(!login.is_primary(), "the channel kept");
        assert!(!dir.join(OLD_FILE).exists() && dir.join(FILE).exists());
        assert!(Store::load(&dir).get().is_some(), "read from the new file");
        store.set(None);
        assert!(!dir.join(FILE).exists(), "signing out removes it");
        std::fs::write(dir.join(FILE), "unreadable").unwrap();
        Store::load(&dir).save();
        assert!(dir.join(FILE).exists(), "one that won't read is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_quoted_values() {
        let page = r#"{"SESSION_INDEX":"1","datasyncId":"a||"}"#;
        assert_eq!(quoted(page, "\"SESSION_INDEX\":\""), Some("1"));
        assert_eq!(quoted(page, "\"datasyncId\":\""), Some("a||"));
        assert_eq!(quoted(page, "\"missing\":\""), None);
    }

    #[test]
    fn auth_headers_match_across_clients() {
        let login = Login {
            cookie: "SAPISID=secret".into(),
            channel_syncid: Some("page42".into()),
            session_index: None,
        };
        let origin = "https://music.youtube.com";
        let headers: Vec<(&str, String)> = login
            .auth_headers(origin)
            .map(|(k, v)| (k, v.into_owned()))
            .collect();
        assert_eq!(headers[0], ("cookie", "SAPISID=secret".into()));
        assert_eq!(headers[1].0, "Authorization");
        assert!(headers[1].1.starts_with("SAPISIDHASH "));
        assert_eq!(headers[2], ("X-Goog-AuthUser", "0".into()));
        assert_eq!(headers[3], ("X-Goog-PageId", "page42".into()));

        let api_req = login
            .sign(crate::http::client().get(origin), origin)
            .build()
            .unwrap();
        let upload_req = login
            .sign(crate::http::upload_client().get(origin), origin)
            .build()
            .unwrap();
        for name in ["cookie", "x-goog-authuser", "x-goog-pageid"] {
            assert_eq!(api_req.headers().get(name), upload_req.headers().get(name));
        }
        assert!(api_req.headers().contains_key("authorization"));
        assert!(upload_req.headers().contains_key("authorization"));
    }
}
