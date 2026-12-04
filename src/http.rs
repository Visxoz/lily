//! The HTTP clients the app's own requests use, limited to the hosts YouTube
//! Music needs, and sharing connections per host.

use std::{
    sync::{Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use reqwest::{Url, redirect};

use crate::i18n::{tr, tr_noop};

/// Domains the app talks to, with their subdomains: YouTube's API and
/// player, the audio streams, and artwork.
const ALLOWED_DOMAINS: &[&str] = &[
    "youtube.com",
    "googlevideo.com",
    "ytimg.com",
    "googleusercontent.com",
    "ggpht.com",
    // Built-in artwork, such as Liked music's.
    "gstatic.com",
];
const MAX_REDIRECTS: usize = 10;
/// Idle connections are kept, with HTTP/2 pings, so the next song's requests
/// minutes later skip the TCP and TLS handshakes.
const POOL_IDLE: Duration = Duration::from_secs(5 * 60);
const KEEP_ALIVE_EVERY: Duration = Duration::from_secs(30);
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);

pub fn open_in_browser(url: &Url) {
    if !browsable(url) {
        log::warn!("refused to open a link in the browser");
        return;
    }
    crate::platform::shell_open(url.as_str().as_ref());
}

/// Only web links, as the shell runs whatever it's given, and none with a `"`,
/// which the url crate keeps in hosts and could break out of the browser's
/// command-line quotes.
fn browsable(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && !url.as_str().contains('"')
}

/// HTTPS on an allowed domain. Every URL from YouTube's responses is checked
/// with this before it is fetched.
pub fn allowed(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| within(&url, ALLOWED_DOMAINS))
}

/// Whether `url` is HTTPS on one of `domains` or a subdomain of one.
pub fn within(url: &Url, domains: &[&str]) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some_and(|host| {
            domains.iter().any(|domain| {
                host == *domain
                    || host
                        .strip_suffix(domain)
                        .is_some_and(|sub| sub.ends_with('.'))
            })
        })
}

/// Follows redirects only within `domains`; any other fails the request.
pub fn redirects(domains: &'static [&'static str]) -> redirect::Policy {
    redirects_if(move |url| within(url, domains))
}

fn redirects_if(allowed: impl Fn(&Url) -> bool + Send + Sync + 'static) -> redirect::Policy {
    redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            attempt.error("too many redirects")
        } else if allowed(attempt.url()) {
            attempt.follow()
        } else {
            let origin = attempt.url().origin().ascii_serialization();
            attempt.error(format!("blocked a redirect to {origin}"))
        }
    })
}

/// The user's own proxy, read once at startup by `load_proxy`, as the
/// clients are built once. Unset, they follow Windows' proxy setting.
// shortcut: reqwest reads only Windows' manual "Use a proxy server" address,
// not a setup script, automatic detection or per-protocol servers; PAC would
// need WinHTTP's WinHttpGetProxyForUrl.
static PROXY: OnceLock<(Url, reqwest::Proxy)> = OnceLock::new();

fn proxy_path() -> std::path::PathBuf {
    crate::settings::data_dir().join("proxy.bin")
}

/// Takes the saved proxy into use. Encrypted, as its address may hold a
/// password.
pub fn load_proxy() {
    let Some(saved) = crate::platform::secret::read(&proxy_path()) else {
        return;
    };
    match parse_proxy(&saved) {
        Ok(proxy) => {
            log::info!(
                "connecting through the proxy at {}",
                proxy_address(&proxy.0)
            );
            let _ = PROXY.set(proxy);
        }
        Err(e) => log::warn!("ignoring the saved proxy: {e}"),
    }
}

/// Saves `text` as the proxy for the next start, or none when it is empty.
/// Returns its address without any password, and whether it differs from
/// the one in use, credentials included. Errors are in English.
pub fn save_proxy(text: &str) -> Result<(Option<String>, bool), &'static str> {
    let url = if text.trim().is_empty() {
        match std::fs::remove_file(proxy_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(tr_noop!("Couldn't clear the saved proxy."));
            }
            _ => None,
        }
    } else {
        let (url, _) = parse_proxy(text)?;
        crate::platform::secret::write(&proxy_path(), url.as_str())
            .map_err(|_| tr_noop!("Couldn't save the proxy."))?;
        Some(url)
    };
    let pending = PROXY.get().map(|(u, _)| u) != url.as_ref();
    Ok((url.as_ref().map(proxy_address), pending))
}

/// The proxy in use, without any password.
pub fn proxy_in_use() -> Option<String> {
    PROXY.get().map(|(url, _)| proxy_address(url))
}

/// Whether Lily's requests go through a proxy Windows' own fetches don't
/// follow: the user's own, or the variables reqwest reads.
pub fn proxy_unknown_to_windows() -> bool {
    PROXY.get().is_some()
        || ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
}

/// WebView2's flag for the proxy in use.
pub fn proxy_server_arg() -> Option<String> {
    PROXY.get().map(|(url, _)| proxy_server_flag(url))
}

/// Built from the parsed parts, never the text typed, as it joins a command
/// line. Chromium takes no password, and resolves names through SOCKS5 itself.
fn proxy_server_flag(url: &Url) -> String {
    let address = proxy_address(url).replacen("socks5h://", "socks5://", 1);
    format!("--proxy-server={address}")
}

/// A proxy address as typed: HTTP, HTTPS or SOCKS5, with a host and a port.
/// Without a scheme, HTTP. Its error is in English, for Settings to show
/// through `i18n::text` and the log as it is.
fn parse_proxy(text: &str) -> Result<(Url, reqwest::Proxy), &'static str> {
    let text = text.trim();
    // A sign-in's @, # or / otherwise end the user name or password early.
    let bad = if text.contains('@') {
        tr_noop!(
            "That isn't a proxy address. Write @, # or / in a user name or password as %40, %23 or %2F."
        )
    } else {
        tr_noop!("That isn't a proxy address, like http://127.0.0.1:8080.")
    };
    let url = if text.contains("://") {
        Url::parse(text)
    } else {
        Url::parse(&format!("http://{text}"))
    }
    .map_err(|_| bad)?;
    if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h") {
        return Err(tr_noop!("Use an http:// or socks5:// address."));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(tr_noop!("The address needs a host."));
    }
    if url.port_or_known_default().is_none() {
        return Err(tr_noop!("The address needs a port, like :1080."));
    }
    // hyper-util parses it again as an `http::Uri`, and goes direct should
    // that fail.
    if url.as_str().parse::<::http::Uri>().is_err() {
        return Err(bad);
    }
    let proxy = reqwest::Proxy::all(url.as_str()).map_err(|_| bad)?;
    Ok((url, proxy))
}

/// Scheme, host and port, leaving out any user name and password.
fn proxy_address(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or_default();
    format!("{}://{host}:{port}", url.scheme())
}

/// The user's proxy, should they have set one; otherwise reqwest follows
/// Windows' setting and the `HTTPS_PROXY` variables.
pub fn proxied(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    match PROXY.get() {
        Some((_, proxy)) => builder.proxy(proxy.clone()),
        None => builder,
    }
}

/// Keeps connections to YouTube's hosts open for reuse.
fn keep_alive(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    builder
        .pool_idle_timeout(POOL_IDLE)
        .http2_keep_alive_interval(KEEP_ALIVE_EVERY)
        .http2_keep_alive_timeout(KEEP_ALIVE_TIMEOUT)
        .http2_keep_alive_while_idle(true)
}

pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        proxied(keep_alive(reqwest::Client::builder()))
            .timeout(Duration::from_secs(15))
            // The sign-in check's page sends ~20 KB of headers; hyper allows 16.
            .http2_max_header_list_size(64 * 1024)
            .redirect(redirects(ALLOWED_DOMAINS))
            .build()
            .expect("HTTP client builds")
    })
}

/// Apple Music's and Spotify's web players, APIs and clips, Deezer's search
/// and Tidal's API and clips, for animated artwork. Exact hosts, as nothing
/// else on those domains is needed.
const MOTION_HOSTS: &[&str] = &[
    "music.apple.com",
    "amp-api.music.apple.com",
    "mvod.itunes.apple.com",
    "open.spotify.com",
    "open.spotifycdn.com",
    "api-partner.spotify.com",
    "spclient.wg.spotify.com",
    "canvaz.scdn.co",
    "api.deezer.com",
    "api.tidal.com",
    "resources.tidal.com",
];

/// HTTPS on exactly one of `hosts`.
fn on_host(url: &Url, hosts: &[&str]) -> bool {
    url.scheme() == "https" && url.host_str().is_some_and(|host| hosts.contains(&host))
}

/// Every URL from Apple's, Spotify's and Tidal's answers is checked with this.
pub fn motion_allowed(url: &Url) -> bool {
    on_host(url, MOTION_HOSTS)
}

/// For sites besides YouTube: read timeouts rather than a whole one, as
/// their answers stream in or run to megabytes, and redirects kept to `hosts`.
fn site_client(
    user_agent: &str,
    connect: Duration,
    read: Duration,
    hosts: &'static [&'static str],
) -> reqwest::Client {
    proxied(keep_alive(reqwest::Client::builder()))
        .user_agent(user_agent)
        .connect_timeout(connect)
        .read_timeout(read)
        .redirect(redirects_if(move |url| on_host(url, hosts)))
        .build()
        .expect("HTTP client builds")
}

/// For animated artwork, whose scripts and clips run to megabytes.
pub fn motion_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        site_client(
            crate::streams::premium::WEB_USER_AGENT,
            Duration::from_secs(15),
            Duration::from_secs(20),
            MOTION_HOSTS,
        )
    })
}

/// Lyrics sites besides YouTube. Exact hosts, as nothing else on those
/// domains is needed.
const LYRICS_HOSTS: &[&str] = &[
    crate::api::lyrics::hub::HOST,
    "lrc.red",
    "lrclib.net",
    "mobileservice.kugou.com",
    "krcs.kugou.com",
];

/// For lyrics sites, whose hub answer streams in site by site; short, as
/// lyrics wait on them.
pub fn lyrics_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        site_client(
            // LRCLIB asks clients to name themselves.
            concat!("Lily/", env!("CARGO_PKG_VERSION")),
            Duration::from_secs(4),
            Duration::from_secs(4),
            LYRICS_HOSTS,
        )
    })
}

/// Better Lyrics' translation service, and Google's keyless one after it.
/// Exact hosts, as nothing else on those domains is needed.
const TRANSLATE_HOSTS: &[&str] = &[
    "unison.betterlyrics.org",
    "translate.googleapis.com",
    "clients5.google.com",
];

/// For translating lyrics, asked only once the user turns it on.
pub fn translate_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        site_client(
            concat!("Lily/", env!("CARGO_PKG_VERSION")),
            Duration::from_secs(5),
            Duration::from_secs(10),
            TRANSLATE_HOSTS,
        )
    })
}

/// A busy answer without `Retry-After` seconds holds its host this long.
const BUSY_HOLD: Duration = Duration::from_secs(60);
/// So a wrong `Retry-After` can't silence a site for long.
const LONGEST_HOLD: Duration = Duration::from_secs(5 * 60);

/// Lyrics and motion hosts that answered busy, and until when; at most one
/// entry per allowed host.
static HOLDS: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

fn holds() -> MutexGuard<'static, Vec<(String, Instant)>> {
    HOLDS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn held_at(holds: &[(String, Instant)], host: &str, at: Instant) -> bool {
    holds.iter().any(|(h, until)| h == host && *until > at)
}

pub fn held(host: &str) -> bool {
    held_at(&holds(), host, Instant::now())
}

/// Never shortens a longer hold.
fn hold(holds: &mut Vec<(String, Instant)>, host: &str, until: Instant) {
    match holds.iter_mut().find(|(h, _)| h == host) {
        Some((_, kept)) => *kept = (*kept).max(until),
        None => holds.push((host.to_owned(), until)),
    }
}

/// A 429's or 503's hold: `Retry-After` seconds, else `BUSY_HOLD`, capped.
// shortcut: an HTTP-date `Retry-After` counts as none, as no date parser is a
// dependency; read it should a site send one.
fn hold_after(
    status: reqwest::StatusCode,
    retry_after: Option<&reqwest::header::HeaderValue>,
) -> Option<Duration> {
    use reqwest::StatusCode;
    if !matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return None;
    }
    let asked = retry_after.and_then(|value| value.to_str().ok()?.trim().parse().ok());
    Some(
        asked
            .map_or(BUSY_HOLD, Duration::from_secs)
            .min(LONGEST_HOLD),
    )
}

/// Sends unless the host is held, failing at once if so; a busy answer holds
/// it. Errors leave out the URL, as some carry tokens.
pub async fn send_unless_busy(
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, String> {
    let (client, request) = request.build_split();
    let request = request.map_err(|e| e.without_url().to_string())?;
    let host = request.url().host_str().unwrap_or_default().to_owned();
    if held(&host) {
        return Err("the site is busy, so left alone a while".to_owned());
    }
    let response = client
        .execute(request)
        .await
        .map_err(|e| e.without_url().to_string())?;
    let retry_after = response.headers().get(reqwest::header::RETRY_AFTER);
    if let Some(wait) = hold_after(response.status(), retry_after) {
        hold(&mut holds(), &host, Instant::now() + wait);
        log::info!("{host} is busy, so left alone for {} s", wait.as_secs());
    }
    Ok(response)
}

/// Where the AI music list and AutoEq's corrections are kept.
const GITHUB_HOSTS: &[&str] = &["raw.githubusercontent.com"];

/// A file from `GITHUB_HOSTS`, refused past `limit` bytes. Errors leave out
/// the URL.
pub async fn github_file(url: impl reqwest::IntoUrl, limit: usize) -> Result<Vec<u8>, String> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        site_client(
            crate::scrobbling::USER_AGENT,
            Duration::from_secs(10),
            Duration::from_secs(10),
            GITHUB_HOSTS,
        )
    });
    let response = (client.get(url).send().await)
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.without_url().to_string())?;
    body(response, limit).await
}

/// Why an HTTP fetch failed; `offline` when no HTTP answer arrived, `lasting`
/// when YouTube refused a song for good.
#[derive(Debug, Clone)]
pub struct FetchError {
    pub message: String,
    pub offline: bool,
    pub lasting: bool,
}

impl From<reqwest::Error> for FetchError {
    fn from(error: reqwest::Error) -> Self {
        let offline = is_offline(&error);
        Self {
            message: error.without_url().to_string(),
            offline,
            lasting: false,
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<String> for FetchError {
    fn from(message: String) -> Self {
        Self {
            message,
            offline: false,
            lasting: false,
        }
    }
}

impl From<&str> for FetchError {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}

impl FetchError {
    /// What the user is shown: reqwest's words for a dropped connection mean
    /// little, so those read in the language shown; the rest stay English.
    pub fn text(&self) -> &str {
        if self.offline {
            tr!("No internet connection")
        } else {
            &self.message
        }
    }
}

impl From<FetchError> for String {
    fn from(error: FetchError) -> Self {
        error.text().to_owned()
    }
}

/// Whether a reqwest error means no HTTP answer arrived, excluding blocked
/// redirects and malformed requests.
fn is_offline(error: &reqwest::Error) -> bool {
    error.status().is_none() && !error.is_redirect() && !error.is_builder()
}

/// Sends `request` and reads its answer as text, failing on an error status.
/// Errors start with `what` and leave out the URL, as premium.log keeps none.
pub async fn text(request: reqwest::RequestBuilder, what: &str) -> Result<String, FetchError> {
    let fail = |e: reqwest::Error| {
        let error = FetchError::from(e);
        FetchError {
            message: format!("{what}: {error}"),
            ..error
        }
    };
    request
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(fail)?
        .text()
        .await
        .map_err(fail)
}

/// A response's body, refused past `limit` bytes so a hostile answer can't
/// fill the memory.
pub async fn body(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let expected = response.content_length().unwrap_or(0).min(limit as u64);
    let mut bytes = Vec::with_capacity(expected as usize);
    each_chunk(response, limit, |chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })
    .await?;
    Ok(bytes)
}

/// Hands `take` the body a chunk at a time, failing past `limit` bytes; one
/// said to be larger isn't downloaded at all.
pub async fn each_chunk(
    mut response: reqwest::Response,
    limit: usize,
    mut take: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    const TOO_LARGE: &str = "the answer was far too large";
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err(TOO_LARGE.to_owned());
    }
    let mut total = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        total += chunk.len();
        if total > limit {
            return Err(TOO_LARGE.to_owned());
        }
        take(&chunk)?;
    }
    Ok(())
}

/// For the audio download thread. No compression, as byte ranges must be the
/// bytes on the wire; the long idle pool keeps the warm-up's connection.
pub fn blocking_client() -> &'static reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let builder = match PROXY.get() {
            Some((_, proxy)) => reqwest::blocking::Client::builder().proxy(proxy.clone()),
            None => reqwest::blocking::Client::builder(),
        };
        builder
            .pool_idle_timeout(POOL_IDLE)
            // So a stream soon leaves a host that won't answer; room for a slow proxy.
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .no_gzip()
            .no_brotli()
            .redirect(redirects(ALLOWED_DOMAINS))
            .build()
            .expect("HTTP client builds")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_youtube_hosts_over_https() {
        assert!(allowed("https://music.youtube.com/youtubei/v1/player"));
        assert!(allowed("https://www.youtube.com/s/player/abc/base.js"));
        assert!(allowed(
            "https://rr3---sn-abc.googlevideo.com/videoplayback?x=1"
        ));
        assert!(allowed("https://i.ytimg.com/vi/x/hqdefault.jpg"));
        assert!(allowed("https://lh3.googleusercontent.com/abc=w120-h120"));
        assert!(allowed("https://yt3.ggpht.com/abc=s88"));
        assert!(allowed(
            "https://www.gstatic.com/youtube/media/ytm/images/pbg/liked-music-@576.png"
        ));
    }

    #[test]
    fn a_dropped_connection_shows_as_offline() {
        let error = |offline| FetchError {
            message: "error sending request".into(),
            offline,
            lasting: false,
        };
        assert_eq!(String::from(error(true)), "No internet connection");
        assert_eq!(String::from(error(false)), "error sending request");
        assert_eq!(error(true).to_string(), "error sending request");
    }

    #[test]
    fn lyrics_keep_to_their_sites() {
        let allowed = |url: &str| on_host(&Url::parse(url).unwrap(), LYRICS_HOSTS);
        assert!(allowed("https://lrclib.net/api/get"));
        assert!(allowed("https://lyrics.api.dacubeking.com/v2/lyrics"));
        assert!(!allowed("http://lrclib.net/"), "plain HTTP");
        assert!(!allowed("https://kugou.com/"));
        assert!(!allowed("https://lrc.red.evil.com/"));
    }

    #[test]
    fn translations_keep_to_their_services() {
        let allowed = |url: &str| on_host(&Url::parse(url).unwrap(), TRANSLATE_HOSTS);
        assert!(allowed("https://unison.betterlyrics.org/translate"));
        assert!(allowed(
            "https://translate.googleapis.com/translate_a/single"
        ));
        assert!(allowed("https://clients5.google.com/translate_a/t"));
        assert!(!allowed("http://translate.googleapis.com/"), "plain HTTP");
        assert!(!allowed("https://translate.google.com/"));
        assert!(!allowed("https://betterlyrics.org/"));
    }

    #[test]
    fn holds_a_busy_host_as_long_as_it_asks_within_five_minutes() {
        use reqwest::{StatusCode, header::HeaderValue};
        let after = |status: u16, header: Option<&str>| {
            let header = header.map(|h| HeaderValue::from_str(h).unwrap());
            hold_after(StatusCode::from_u16(status).unwrap(), header.as_ref())
        };
        let secs = |s| Some(Duration::from_secs(s));
        assert_eq!(after(429, None), secs(60));
        assert_eq!(after(429, Some(" 30 ")), secs(30));
        assert_eq!(after(503, None), secs(60));
        assert_eq!(after(503, Some("120")), secs(120));
        assert_eq!(after(429, Some("86400")), secs(300), "capped");
        assert_eq!(after(429, Some("0")), secs(0));
        assert_eq!(
            after(503, Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            secs(60),
            "a date counts as none"
        );
        assert_eq!(after(429, Some("-5")), secs(60));
        for status in [200, 404, 500] {
            assert_eq!(after(status, Some("30")), None, "{status}");
        }
    }

    #[test]
    fn a_hold_lapses_and_is_never_shortened() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut holds = Vec::new();
        hold(&mut holds, "busy.example", at(60));
        assert!(held_at(&holds, "busy.example", start));
        assert!(!held_at(&holds, "other.example", start));
        assert!(!held_at(&holds, "busy.example", at(60)), "lapsed");
        hold(&mut holds, "busy.example", at(10));
        assert!(held_at(&holds, "busy.example", at(59)), "kept the longer");
        hold(&mut holds, "busy.example", at(90));
        assert!(held_at(&holds, "busy.example", at(89)));
        assert_eq!(holds.len(), 1);
    }

    #[test]
    fn blocks_everything_else() {
        assert!(!allowed("http://music.youtube.com/"), "plain HTTP");
        assert!(!allowed("https://youtube.com.evil.com/"));
        assert!(!allowed("https://evilyoutube.com/"));
        assert!(!allowed("https://example.com/image.jpg"));
        assert!(!allowed("https://accounts.google.com/"));
        assert!(!allowed("file:///C:/Windows/System32/calc.exe"));
        assert!(!allowed("not a url"));
    }

    #[test]
    fn takes_proxy_addresses_with_a_host_and_port() {
        let address = |text| parse_proxy(text).map(|(url, _)| proxy_address(&url));
        assert_eq!(address("127.0.0.1:8080").unwrap(), "http://127.0.0.1:8080");
        assert_eq!(
            address(" socks5h://user:secret@proxy.example:1080 ").unwrap(),
            "socks5h://proxy.example:1080",
            "no password shown"
        );
        assert_eq!(address("https://[::1]:3128").unwrap(), "https://[::1]:3128");
        assert_eq!(address("http://proxy").unwrap(), "http://proxy:80");
        assert!(address("ftp://proxy:21").is_err());
        assert!(address("socks5://proxy").is_err(), "no port to assume");
        assert!(address("http://:8080").is_err());
        assert!(address("not a proxy").is_err());
        assert!(address("socks5://prøxy.lan:1080").is_err(), "not a URI");
        assert!(
            address("http://user:pa#ss@proxy:8080")
                .unwrap_err()
                .contains("%23"),
            "says how to write a password's #"
        );
        assert!(address("http://user:pa%23ss@proxy:8080").is_ok());
    }

    #[test]
    fn gives_webview2_the_proxy_without_its_password() {
        let flag = |text| proxy_server_flag(&parse_proxy(text).unwrap().0);
        assert_eq!(
            flag("socks5h://user:secret@127.0.0.1:1080"),
            "--proxy-server=socks5://127.0.0.1:1080"
        );
        assert_eq!(flag("10.0.0.1:3128"), "--proxy-server=http://10.0.0.1:3128");
    }

    #[test]
    fn opens_only_plain_web_links() {
        let browsable = |s: &str| browsable(&Url::parse(s).unwrap());
        assert!(browsable("https://www.last.fm/api/auth/?api_key=k&token=t"));
        assert!(browsable("http://example.com/a b?q=\"x\""), "escaped");
        assert!(!browsable("https://a\"b.com/"), "kept in the host");
        assert!(!browsable("file:///C:/Windows/System32/calc.exe"));
        assert!(!browsable("ms-settings:privacy"));
        assert!(!browsable("javascript:alert(1)"));
    }
}
