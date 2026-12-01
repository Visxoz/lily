//! The sign-in: the account's cookie, which login and channel it asks as,
//! and keeping it as YouTube renews it.

use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex, RwLock,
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
/// Where versions before 0.2.1 kept it, as `{"auth_cookie": Login}`.
const OLD_FILE: &str = "rustypipe_cache.bin";

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Login {
    pub cookie: String,
    /// A brand channel's page ID.
    #[serde(alias = "account_syncid", skip_serializing_if = "Option::is_none")]
    channel_syncid: Option<String>,
    /// Which of the browser's logins it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_index: Option<String>,
}

impl Login {
    /// The login's own identity: its first session, and no brand channel.
    pub fn is_primary(&self) -> bool {
        self.channel_syncid.is_none() && self.session_index.as_deref().is_none_or(|i| i == "0")
    }

    pub fn sign(
        &self,
        mut request: reqwest::RequestBuilder,
        origin: &str,
    ) -> reqwest::RequestBuilder {
        request = request.header(COOKIE, &self.cookie);
        if let Some(auth) = authorization(&self.cookie, origin, unix_secs()) {
            request = request.header("Authorization", auth);
        }
        if let Some(index) = &self.session_index {
            request = request.header("X-Goog-AuthUser", index);
        }
        if let Some(page) = &self.channel_syncid {
            request = request.header("X-Goog-PageId", page);
        }
        request
    }
}

/// The login, kept encrypted in the data folder.
pub(super) struct Store {
    path: PathBuf,
    login: RwLock<Option<Login>>,
    /// One save at a time, each of the latest login, so an older copy is
    /// never written over a newer one.
    saving: Mutex<()>,
    /// Changed since read or saved, so a file that failed to read is never
    /// written over.
    changed: AtomicBool,
}

impl Store {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(FILE);
        let login = match secret::read(&path) {
            Some(text) => serde_json::from_str(&text).ok(),
            // Not over one that failed to read.
            None if !path.exists() => migrate(dir, &path),
            None => None,
        };
        Self {
            path,
            login: RwLock::new(login),
            saving: Mutex::default(),
            changed: AtomicBool::default(),
        }
    }

    pub fn get(&self) -> Option<Login> {
        self.read().clone()
    }

    pub fn set(&self, login: Option<Login>) {
        *self.login.write().unwrap() = login;
        self.changed.store(true, Ordering::Relaxed);
        self.save();
    }

    /// Writes the login, should it have changed.
    pub fn save(&self) {
        let _one = self.saving.lock().unwrap();
        if !self.changed.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Err(e) = save(&self.path, self.get().as_ref()) {
            log::warn!("could not save the sign-in: {e}");
            self.changed.store(true, Ordering::Relaxed);
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Option<Login>> {
        self.login.read().unwrap()
    }

    pub fn has_login(&self) -> bool {
        self.read().is_some()
    }

    pub fn is_primary(&self) -> bool {
        self.read().as_ref().is_some_and(Login::is_primary)
    }

    /// Takes in the `Set-Cookie` values of an answer to a request that sent
    /// `sent`, as a browser does, unless the login has changed since.
    pub fn take_cookies<'a>(
        &self,
        sent: &str,
        set_cookie: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        let Some(login) = sapisid(sent) else {
            return false;
        };
        let mut stored = self.login.write().unwrap();
        let Some(stored) = stored
            .as_mut()
            .filter(|s| sapisid(&s.cookie) == Some(login))
        else {
            return false;
        };
        match merge_set_cookies(&stored.cookie, set_cookie) {
            Some(cookie) => {
                stored.cookie = cookie;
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
            // An older version's copy left behind would sign back in.
            let _ = std::fs::remove_file(path.with_file_name(OLD_FILE));
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        }
    }
}

/// Moves an older version's sign-in to `path`, leaving it where it was
/// should that fail.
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

fn id_like(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Which login and channel `cookie` asks as, from YouTube's page; `None`
/// when it signs in as no one.
pub(super) async fn session(cookie: String) -> Result<Option<Login>, Error> {
    let request = crate::http::client()
        .get("https://www.youtube.com/results?search_query=")
        .header(USER_AGENT, WEB_USER_AGENT)
        .header(COOKIE, &cookie);
    let fail = |e: reqwest::Error| Error::Failed(format!("the sign-in check: {}", e.without_url()));
    let unexpected = || Error::Failed("YouTube's page has changed".into());
    let response = (request.send().await)
        .and_then(reqwest::Response::error_for_status)
        .map_err(fail)?;
    // A redirect elsewhere drops the cookie, so that page can't say.
    if response.url().host_str() != Some("www.youtube.com") {
        return Err(unexpected());
    }
    let html = response.text().await.map_err(fail)?;
    if !html.contains("\"USER_SESSION_ID\":\"") {
        // Only a page that says so signs out: not a consent page or a renamed key.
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
        _ if id_like(first) => Some(first.to_owned()),
        // Never the login's own in place of its channel.
        _ => return Err(unexpected()),
    };
    Ok(Some(Login {
        cookie,
        channel_syncid,
        session_index: Some(session_index.to_owned()),
    }))
}

/// A `Cookie` header's value from one pasted, or from a Netscape cookie file's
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
    Ok(cookie)
}

/// `cookie` with the youtube.com-wide cookies of `set_cookie` (`Set-Cookie`
/// values) put in by name, or `None` when that changes nothing. Deletions are
/// left out, so a session is only ever ended by signing out.
fn merge_set_cookies<'s>(
    cookie: &str,
    set_cookie: impl IntoIterator<Item = &'s str>,
) -> Option<String> {
    let this_year = time::OffsetDateTime::now_utc().year();
    let mut jar: Vec<(&str, &str)> = cookie
        .split(';')
        .filter_map(|c| c.trim().split_once('='))
        .collect();
    let mut changed = false;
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
        if name.is_empty() || !domain_wide || deleted {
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

/// Whether an answer was served signed out, as YouTube answers a request
/// whose cookie belongs to a session that has ended.
pub fn answered_signed_out(body: &str) -> bool {
    body.contains(r#""key":"logged_in","value":"0""#)
}

/// Whether an answer was served signed in, so the account's state in it,
/// such as what is saved, can be read.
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
    fn takes_renewed_cookies_but_not_deletions() {
        let cookie = "SID=a; __Secure-1PSIDTS=old; SAPISID=s";
        let merged = merge_set_cookies(
            cookie,
            [
                "__Secure-1PSIDTS=new; Domain=.youtube.com; Path=/; Secure; HttpOnly",
                "SIDCC=c; expires=Fri, 19-Nov-2099 10:00:00 GMT; path=/; domain=youtube.com",
                "SID=EXPIRED; Domain=.youtube.com; Expires=Thu, 01-Jan-1970 00:00:10 GMT",
                "SAPISID=gone; Domain=.youtube.com; Max-Age=0",
                "YSC=host-only; Path=/",
                "NID=z; Domain=.google.com",
            ],
        );
        assert_eq!(
            merged.as_deref(),
            Some("SID=a; __Secure-1PSIDTS=new; SAPISID=s; SIDCC=c")
        );
        assert_eq!(
            merge_set_cookies(cookie, ["SID=a; Domain=.youtube.com"]),
            None,
            "nothing changed"
        );
        assert_eq!(
            merge_set_cookies(cookie, ["SID=; Domain=.youtube.com"]),
            None
        );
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
}
