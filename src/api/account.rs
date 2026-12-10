use std::future::Future;

use serde_json::Value;

use super::{
    Api, Result, err,
    innertube::{Error, REMIX, WEB, answered_signed_out, masks},
};

impl Api {
    /// Signs in with a `Cookie` header's value or a Netscape cookie file.
    pub async fn sign_in(&self, cookie: &str) -> Result<()> {
        self.tube.sign_in(cookie).await.map_err(err)?;
        self.home_prefetch.clear();
        self.cache.clear();
        super::forget_tracking();
        Ok(())
    }

    pub async fn sign_out(&self) {
        self.tube.sign_out();
        self.home_prefetch.clear();
        self.cache.clear();
        super::forget_tracking();
    }

    /// The guide has the current picture, while the account menu can keep
    /// serving the one before a change, so the menu is only a fallback.
    pub async fn account_photo(&self) -> Result<Option<String>> {
        let guide = self
            .user_query()
            .no_session_watch()
            .field_mask(masks::GUIDE_PHOTO)
            .post_as(WEB, "guide", serde_json::json!({}))
            .await;
        match guide {
            Ok(body) => match guide_photo(&body) {
                Some(url) => return Ok(Some(url)),
                None => log::debug!("the guide has no account picture"),
            },
            Err(e) => log::debug!("the guide failed: {e}"),
        }
        let menu = self
            .user_query()
            .field_mask(masks::ACCOUNT_MENU)
            .post_as(REMIX, "account/account_menu", serde_json::json!({}))
            .await
            .map_err(err)?;
        Ok(menu_photo(&menu))
    }

    /// Whether a sign-in cookie is stored, without asking YouTube.
    pub fn has_cookie(&self) -> bool {
        self.tube.has_login()
    }

    /// The stored `Cookie` header, kept current by answers and `rotate_cookies`.
    pub fn cookie(&self) -> Option<String> {
        self.tube.cookie()
    }

    /// Whether the stored sign-in asks as its login's primary identity, as
    /// the Premium path's requests do (`X-Goog-AuthUser: 0`, no page ID).
    pub fn signs_in_as_primary(&self) -> bool {
        self.tube.is_primary()
    }

    /// Asks Google for fresh session cookies, as an open YouTube tab does:
    /// nothing else renews the app's own session. `false` when the stored
    /// login is no longer the one renewed, as after signing out or in meanwhile.
    pub async fn rotate_cookies(&self) -> Result<bool> {
        let Some(cookie) = self.cookie() else {
            return Err("not signed in".into());
        };
        let response = crate::http::client()
            .post(ROTATE_URL)
            .header(
                reqwest::header::USER_AGENT,
                crate::streams::premium::WEB_USER_AGENT,
            )
            .header(reqwest::header::ORIGIN, ROTATE_ORIGIN)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::COOKIE, &cookie)
            .body(ROTATE_BODY)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| err(e.without_url()))?;
        // Only youtube.com may set youtube.com's cookies, should it redirect.
        if !crate::http::within(response.url(), &["youtube.com"]) {
            return Err("the renewal was redirected off youtube.com".into());
        }
        if self.tube.take_cookies(&cookie, response.headers()) {
            log::info!("renewed the sign-in");
        }
        self.save_session();
        // A 200 that set nothing new still renews, so the login is compared.
        Ok(same_login(&cookie, self.cookie().as_deref()))
    }

    /// Saves the session's cookie with what responses have changed in it.
    pub fn save_session(&self) {
        self.tube.save();
    }

    /// Waits for YouTube to answer a request sent with the cookie as signed
    /// out, as it does once the session has ended.
    pub async fn sign_in_lost(&self) {
        self.tube.signed_out().await;
    }

    /// Checks the stored cookie via a masked account menu call; `None` if unreachable.
    pub async fn cookie_valid(&self) -> Option<bool> {
        if !self.has_cookie() {
            return Some(false);
        }
        session_validity(|| async {
            self.user_query()
                .no_session_watch()
                .field_mask(masks::SESSION_CHECK)
                .post_as(REMIX, "account/account_menu", serde_json::json!({}))
                .await
        })
        .await
    }
}

async fn session_validity<F, Fut>(fetch: F) -> Option<bool>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = std::result::Result<String, Error>>,
{
    match fetch().await {
        Ok(json) => Some(is_signed_in_menu(&json)),
        Err(Error::Status(401, _)) => Some(false),
        Err(e) => {
            log::warn!("could not check the sign-in: {e}");
            None
        }
    }
}

const ROTATE_URL: &str = "https://accounts.youtube.com/RotateCookies";
/// YouTube calls it from a frame on accounts.youtube.com.
const ROTATE_ORIGIN: &str = "https://accounts.youtube.com";
const ROTATE_BODY: &str = r#"[000,"-0000000000000000000"]"#;

/// Whether the cookie `stored` now signs in as the login `sent` named.
fn same_login(sent: &str, stored: Option<&str>) -> bool {
    use crate::streams::premium::sapisid;
    sapisid(sent).is_some_and(|login| stored.and_then(sapisid) == Some(login))
}

const GUIDE_PHOTO: &str = "/userProfile/accountPhoto/thumbnails";
const MENU_HEADER: &str =
    "/openPopupAction/popup/multiPageMenuRenderer/header/activeAccountHeaderRenderer";

/// Locates `activeAccountHeaderRenderer` across all actions rather than assuming index 0.
fn account_menu_header(response: &Value) -> Option<&Value> {
    response["actions"]
        .as_array()?
        .iter()
        .find_map(|action| action.pointer(MENU_HEADER))
}

/// True when the account menu answers signed in with a non-empty account name.
fn is_signed_in_menu(json: &str) -> bool {
    if answered_signed_out(json) {
        return false;
    }
    let Ok(response) = serde_json::from_str::<Value>(json) else {
        return false;
    };
    let Some(header) = account_menu_header(&response) else {
        return false;
    };
    let name = &header["accountName"];
    if let Some(simple) = name["simpleText"].as_str()
        && !simple.trim().is_empty()
    {
        return true;
    }
    name["runs"].as_array().is_some_and(|runs| {
        runs.iter()
            .any(|r| r["text"].as_str().is_some_and(|t| !t.trim().is_empty()))
    })
}

fn guide_photo(json: &str) -> Option<String> {
    let response: Value = serde_json::from_str(json).ok()?;
    pick_photo(response.pointer(GUIDE_PHOTO)?)
}

fn menu_photo(json: &str) -> Option<String> {
    let response: Value = serde_json::from_str(json).ok()?;
    pick_photo(account_menu_header(&response)?.pointer("/accountPhoto/thumbnails")?)
}

/// The largest profile picture in `thumbnails`, as a JPEG: an animated
/// picture otherwise comes as a GIF, which artwork isn't decoded from.
fn pick_photo(thumbnails: &Value) -> Option<String> {
    let url = thumbnails
        .as_array()?
        .iter()
        .max_by_key(|t| t["width"].as_u64().unwrap_or(0))?["url"]
        .as_str()?;
    Some(if url.contains('=') && !url.ends_with("-rj") {
        format!("{url}-rj")
    } else {
        url.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MENU: &str = r#"{"actions":[{"openPopupAction":{"popup":{"multiPageMenuRenderer":{"header":
        {"activeAccountHeaderRenderer":{"accountName":{"runs":[{"text":"Alex"}]},
        "accountPhoto":{"thumbnails":[
            {"url":"https://yt3.ggpht.com/a=s88","width":88,"height":88},
            {"url":"https://yt3.ggpht.com/a=s176","width":176,"height":176}]}}}}}}}]}"#;

    #[test]
    fn reads_the_account_photo_and_scans_all_actions() {
        assert_eq!(
            menu_photo(MENU).as_deref(),
            Some("https://yt3.ggpht.com/a=s176-rj")
        );
        let second_action = r#"{"actions":[
            {"signalServiceEndpoint":{}},
            {"openPopupAction":{"popup":{"multiPageMenuRenderer":{"header":
              {"activeAccountHeaderRenderer":{"accountName":{"simpleText":"Sam"},
              "accountPhoto":{"thumbnails":[{"url":"https://yt3.ggpht.com/b=s176","width":176}]}}}}}}}]}"#;
        assert_eq!(
            menu_photo(second_action).as_deref(),
            Some("https://yt3.ggpht.com/b=s176-rj")
        );
        let guide = r#"{"items":[],"userProfile":{"accountPhoto":{"thumbnails":[
            {"url":"https://yt3.ggpht.com/yti/b=s88-c-k-no-rj"}]}}}"#;
        assert_eq!(
            guide_photo(guide).as_deref(),
            Some("https://yt3.ggpht.com/yti/b=s88-c-k-no-rj")
        );
        assert_eq!(guide_photo(MENU), None);
        assert_eq!(menu_photo("{}"), None);
        assert_eq!(menu_photo("not json"), None);
    }

    #[tokio::test]
    async fn session_validity_from_account_menu() {
        assert!(is_signed_in_menu(MENU));
        assert!(!is_signed_in_menu(r#"{"actions":[]}"#));
        let signed_out = r#"{"responseContext":{"serviceTrackingParams":[{"params":[{"key":"logged_in","value":"0"}]}]},
            "actions":[{"openPopupAction":{"popup":{"multiPageMenuRenderer":{"header":
            {"activeAccountHeaderRenderer":{"accountName":{"runs":[{"text":"Alex"}]}}}}}}}]}"#;
        assert!(!is_signed_in_menu(signed_out));

        assert_eq!(
            session_validity(|| async { Ok(MENU.to_owned()) }).await,
            Some(true)
        );
        assert_eq!(
            session_validity(|| async { Ok(r#"{"actions":[]}"#.to_owned()) }).await,
            Some(false)
        );
        assert_eq!(
            session_validity(|| async { Err(Error::Status(401, String::new())) }).await,
            Some(false)
        );
        assert_eq!(
            session_validity(|| async { Err(Error::Status(403, String::new())) }).await,
            None
        );
        assert_eq!(
            session_validity(|| async { Err(Error::Status(500, String::new())) }).await,
            None
        );
        assert_eq!(
            session_validity(|| async { Err(Error::Failed("offline".into())) }).await,
            None
        );
    }

    #[test]
    fn a_renewal_counts_only_for_the_login_still_stored() {
        let sent = "SID=a; SAPISID=one";
        assert!(same_login(sent, Some("SID=b; SAPISID=one")), "rotated");
        assert!(
            !same_login(sent, Some("SID=a; SAPISID=two")),
            "signed in again"
        );
        assert!(!same_login(sent, None), "signed out");
        assert!(!same_login("SID=a", Some("SID=a")), "no login named");
    }
}
