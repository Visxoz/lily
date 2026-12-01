use super::{
    Api, Result, err,
    innertube::{REMIX, WEB},
};

impl Api {
    /// Signs in with a `Cookie` header's value or a Netscape cookie file.
    pub async fn sign_in(&self, cookie: &str) -> Result<()> {
        self.tube.sign_in(cookie).await.map_err(err)
    }

    pub async fn sign_out(&self) {
        self.tube.sign_out();
    }

    /// The guide has the current picture, while the account menu can keep
    /// serving the one before a change, so the menu is only a fallback.
    pub async fn account_photo(&self) -> Result<Option<String>> {
        let ask = async |client, endpoint: &str| {
            self.user_query()
                .post_as(client, endpoint, serde_json::json!({}))
                .await
        };
        match ask(WEB, "guide").await {
            Ok(guide) => match account_photo(&guide, GUIDE_PHOTO) {
                Some(url) => return Ok(Some(url)),
                None => log::debug!("the guide has no account picture"),
            },
            Err(e) => log::debug!("the guide failed: {e}"),
        }
        let menu = ask(REMIX, "account/account_menu").await.map_err(err)?;
        Ok(account_photo(&menu, MENU_PHOTO))
    }

    /// Whether a sign-in cookie is stored, without asking YouTube.
    pub fn has_cookie(&self) -> bool {
        self.tube.has_login()
    }

    /// The stored session's `Cookie` header, kept current by signed-in
    /// answers and by `rotate_cookies`.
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
        let set_cookie = response.headers().get_all(reqwest::header::SET_COOKIE);
        let set_cookie = set_cookie.iter().filter_map(|v| v.to_str().ok());
        if self.tube.take_cookies(&cookie, set_cookie) {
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

    /// Checks the stored cookie with YouTube, which costs a page load.
    /// `None` when YouTube could not be asked.
    pub async fn cookie_valid(&self) -> Option<bool> {
        self.tube
            .login_valid()
            .await
            .map_err(|e| log::warn!("could not check the sign-in: {e}"))
            .ok()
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
const MENU_PHOTO: &str = "/actions/0/openPopupAction/popup/multiPageMenuRenderer/header/activeAccountHeaderRenderer/accountPhoto/thumbnails";

/// The largest profile picture at `pointer` in a response, as a JPEG: an
/// animated picture otherwise comes as a GIF, which artwork isn't decoded from.
fn account_photo(json: &str, pointer: &str) -> Option<String> {
    let response: serde_json::Value = serde_json::from_str(json).ok()?;
    let url = response
        .pointer(pointer)?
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

    #[test]
    fn reads_the_account_photo() {
        let menu = r#"{"actions":[{"openPopupAction":{"popup":{"multiPageMenuRenderer":{"header":
            {"activeAccountHeaderRenderer":{"accountName":{"runs":[{"text":"Alex"}]},
            "accountPhoto":{"thumbnails":[
                {"url":"https://yt3.ggpht.com/a=s88","width":88,"height":88},
                {"url":"https://yt3.ggpht.com/a=s176","width":176,"height":176}]}}}}}}}]}"#;
        assert_eq!(
            account_photo(menu, MENU_PHOTO).as_deref(),
            Some("https://yt3.ggpht.com/a=s176-rj")
        );
        let guide = r#"{"items":[],"userProfile":{"accountPhoto":{"thumbnails":[
            {"url":"https://yt3.ggpht.com/yti/b=s88-c-k-no-rj"}]}}}"#;
        assert_eq!(
            account_photo(guide, GUIDE_PHOTO).as_deref(),
            Some("https://yt3.ggpht.com/yti/b=s88-c-k-no-rj")
        );
        assert_eq!(account_photo(menu, GUIDE_PHOTO), None);
        assert_eq!(account_photo("{}", MENU_PHOTO), None);
        assert_eq!(account_photo("not json", MENU_PHOTO), None);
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
