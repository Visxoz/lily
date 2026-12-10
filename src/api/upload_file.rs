//! Two-step resumable song upload to YouTube Music (`upload.youtube.com`).

use std::{
    fs::File,
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, ORIGIN, REFERER, USER_AGENT};
use url::Url;

use super::{
    Api, Result, err,
    innertube::{Login, REMIX},
};
use crate::{http, i18n::tr, streams::premium::WEB_USER_AGENT};

/// File extensions YouTube Music accepts for uploaded tracks.
pub const UPLOAD_TYPES: &[&str] = &["mp3", "m4a", "wma", "flac", "ogg"];
/// Maximum file size YouTube Music accepts (300 MiB).
pub const UPLOAD_LIMIT: u64 = 300 << 20;

const UPLOAD_START_URL: &str = "https://upload.youtube.com/upload/usermusic/http";
const MUSIC_REFERER: &str = "https://music.youtube.com/";
const CHUNK_SIZE: usize = 64 << 10;

/// Checks extension and file size before any bytes go over the wire.
pub(crate) fn check_upload(path: &Path, size: u64) -> Result<u64> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    if !ext.as_deref().is_some_and(|e| UPLOAD_TYPES.contains(&e)) {
        return Err(tr!("YouTube Music takes MP3, M4A, WMA, FLAC and OGG files.").to_owned());
    }
    if size == 0 {
        return Err("The file is empty.".into());
    }
    if size >= UPLOAD_LIMIT {
        return Err(tr!("YouTube Music takes files under 300 MB.").to_owned());
    }
    Ok(size)
}

/// Encodes `filename=<name>` as `application/x-www-form-urlencoded`.
fn upload_form(filename: &str) -> String {
    format!("filename={}", http::percent_encode(filename))
}

/// Attaches the YouTube Music client, auth and resumable headers to an upload step.
fn upload_request(
    client: &reqwest::blocking::Client,
    url: Url,
    login: &Login,
    visitor: &str,
) -> reqwest::blocking::RequestBuilder {
    login
        .sign_blocking(client.post(url), REMIX.origin)
        .header(USER_AGENT, WEB_USER_AGENT)
        .header(ORIGIN, REMIX.origin)
        .header("X-Origin", REMIX.origin)
        .header(REFERER, MUSIC_REFERER)
        .header("X-YouTube-Client-Name", REMIX.id)
        .header("X-YouTube-Client-Version", REMIX.version)
        .header("X-Goog-Visitor-Id", visitor)
        .header("X-Goog-Upload-Protocol", "resumable")
}

/// Upload targets carry the account's cookies and auth headers, so only HTTPS `youtube.com` is allowed.
fn validate_upload_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| "YouTube didn't take the file.".to_owned())?;
    if !http::within(&url, &["youtube.com"]) {
        return Err("blocked upload URL outside youtube.com".into());
    }
    Ok(url)
}

/// Streams a file in bounded chunks, emitting whole-percent progress and stopping on cancel.
struct ProgressReader<R, F> {
    inner: R,
    total: u64,
    sent: u64,
    last_pct: u8,
    cancel: Arc<AtomicBool>,
    on_progress: F,
}

impl<R: Read, F: FnMut(u8)> ProgressReader<R, F> {
    fn new(inner: R, total: u64, cancel: Arc<AtomicBool>, on_progress: F) -> Self {
        Self {
            inner,
            total,
            sent: 0,
            last_pct: 0,
            cancel,
            on_progress,
        }
    }
}

impl<R: Read, F: FnMut(u8)> Read for ProgressReader<R, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "upload cancelled",
            ));
        }
        let max = buf.len().min(CHUNK_SIZE);
        let n = self.inner.read(&mut buf[..max])?;
        if n > 0 && self.total > 0 {
            self.sent = self.sent.saturating_add(n as u64);
            let pct = ((self.sent.saturating_mul(100)) / self.total).min(100) as u8;
            if pct != self.last_pct {
                self.last_pct = pct;
                (self.on_progress)(pct);
            }
        }
        Ok(n)
    }
}

impl Api {
    /// Uploads a local song file to the signed-in account's YouTube Music library.
    pub async fn upload_file<F>(
        &self,
        path: PathBuf,
        cancel: Arc<AtomicBool>,
        on_progress: F,
    ) -> Result<()>
    where
        F: FnMut(u8) + Send + 'static,
    {
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .ok_or("That file has no usable name.")?
            .to_owned();
        let login = self
            .tube
            .login()
            .ok_or_else(|| "Sign in to upload songs.".to_owned())?;
        if cancel.load(Ordering::Relaxed) {
            return Err("upload cancelled".into());
        }
        let visitor = self.tube.visitor(false).await.map_err(err)?;

        tokio::task::spawn_blocking(move || -> Result<()> {
            if cancel.load(Ordering::Relaxed) {
                return Err("upload cancelled".into());
            }
            // Open once and size from the handle so Step 1 and Step 2 can't disagree.
            let file = File::open(&path).map_err(err)?;
            let size = check_upload(&path, file.metadata().map_err(err)?.len())?;
            let client = http::upload_client();
            let mut start_url = Url::parse(UPLOAD_START_URL).map_err(err)?;
            start_url
                .query_pairs_mut()
                .append_pair("authuser", login.auth_user());

            let start_req = upload_request(client, start_url, &login, &visitor)
                .header(
                    CONTENT_TYPE,
                    "application/x-www-form-urlencoded;charset=utf-8",
                )
                .header("X-Goog-Upload-Command", "start")
                .header("X-Goog-Upload-Header-Content-Length", size.to_string())
                .body(upload_form(&filename));

            let start_resp = start_req.send().map_err(|e| err(e.without_url()))?;
            let status = start_resp.status();
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err("Sign in again to upload songs.".into());
            }
            if !status.is_success() {
                return Err(format!("YouTube refused the upload ({status})"));
            }
            let target_raw = start_resp
                .headers()
                .get("x-goog-upload-url")
                .and_then(|v| v.to_str().ok())
                .ok_or("YouTube didn't take the file.")?;
            let target = validate_upload_url(target_raw)?;

            if cancel.load(Ordering::Relaxed) {
                return Err("upload cancelled".into());
            }
            let reader = ProgressReader::new(
                BufReader::with_capacity(CHUNK_SIZE, file),
                size,
                Arc::clone(&cancel),
                on_progress,
            );
            let upload_req = upload_request(client, target, &login, &visitor)
                .header("X-Goog-Upload-Command", "upload, finalize")
                .header("X-Goog-Upload-Offset", "0")
                .header(CONTENT_LENGTH, size.to_string())
                .body(reqwest::blocking::Body::sized(reader, size));

            let upload_resp = upload_req.send().map_err(|e| {
                if cancel.load(Ordering::Relaxed) {
                    "upload cancelled".into()
                } else {
                    err(e.without_url())
                }
            })?;
            let status = upload_resp.status();
            match status.as_u16() {
                200 | 201 => Ok(()),
                401 | 403 => Err("Sign in again to upload songs.".into()),
                409 => Err("This song is already in your uploads.".into()),
                _ => Err(format!("YouTube didn't finish the upload ({status})")),
            }
        })
        .await
        .map_err(err)?
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn validates_upload_extensions_and_size_bounds() {
        for ext in ["mp3", "MP3", "m4a", "wma", "flac", "ogg"] {
            let p = PathBuf::from(format!("song.{ext}"));
            assert_eq!(check_upload(&p, 1024), Ok(1024));
        }
        assert!(check_upload(Path::new("song.wav"), 1024).is_err());
        assert!(check_upload(Path::new("song.exe"), 1024).is_err());
        assert!(check_upload(Path::new("song.mp3"), 0).is_err());
        assert!(check_upload(Path::new("song.mp3"), UPLOAD_LIMIT).is_err());
        assert_eq!(
            check_upload(Path::new("song.flac"), UPLOAD_LIMIT - 1),
            Ok(UPLOAD_LIMIT - 1)
        );
    }

    #[test]
    fn encodes_upload_form_safely() {
        assert_eq!(upload_form("song.flac"), "filename=song.flac");
        assert_eq!(
            upload_form("A & B = 100% + C.mp3"),
            "filename=A%20%26%20B%20%3D%20100%25%20%2B%20C.mp3"
        );
        let unicode = upload_form("米津玄師 & Lemon.flac");
        assert!(unicode.is_ascii());
        assert_eq!(
            http::percent_decode(unicode.strip_prefix("filename=").unwrap(), false),
            "米津玄師 & Lemon.flac"
        );
    }

    #[test]
    fn upload_url_allows_only_https_youtube_com() {
        assert!(
            validate_upload_url("https://upload.youtube.com/upload/usermusic/http?upload_id=1")
                .is_ok()
        );
        assert!(validate_upload_url("https://music.youtube.com/upload").is_ok());
        // Cookies & auth headers are sent here, so CDN hosts and plain HTTP must be rejected.
        assert!(validate_upload_url("http://upload.youtube.com/upload").is_err());
        assert!(validate_upload_url("https://rr1.googlevideo.com/upload").is_err());
        assert!(validate_upload_url("https://lh3.googleusercontent.com/upload").is_err());
        assert!(validate_upload_url("https://youtube.com.evil.example/upload").is_err());
    }

    #[test]
    fn progress_reader_reports_percentages_and_honours_cancel() {
        let data = vec![42u8; CHUNK_SIZE * 2];
        let cancel = Arc::new(AtomicBool::new(false));
        let mut seen = Vec::new();
        let mut reader = ProgressReader::new(
            BufReader::with_capacity(CHUNK_SIZE, Cursor::new(data.clone())),
            data.len() as u64,
            Arc::clone(&cancel),
            |pct| seen.push(pct),
        );
        let mut out = Vec::new();
        let mut chunk = vec![0u8; CHUNK_SIZE];
        loop {
            let n = reader.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(out.len(), data.len());
        assert_eq!(seen, [50, 100]);

        cancel.store(true, Ordering::Relaxed);
        let mut cancelled = ProgressReader::new(
            BufReader::with_capacity(CHUNK_SIZE, Cursor::new(data.clone())),
            data.len() as u64,
            cancel,
            |_| {},
        );
        let mut buf = [0u8; 64];
        let err = cancelled.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        // Must not be Interrupted, which io::copy retries forever.
        let copy_err = io::copy(&mut cancelled, &mut io::sink()).unwrap_err();
        assert_eq!(copy_err.kind(), io::ErrorKind::ConnectionAborted);
    }

    #[test]
    fn upload_request_attaches_youtube_and_scotty_headers() {
        let login: Login =
            serde_json::from_str(r#"{"cookie":"SAPISID=secret","session_index":"2"}"#).unwrap();
        let url = Url::parse(UPLOAD_START_URL).unwrap();
        let req = upload_request(http::upload_client(), url, &login, "CgtTest%3D")
            .build()
            .unwrap();
        let headers = req.headers();
        assert_eq!(headers[ORIGIN], REMIX.origin);
        assert_eq!(headers["x-origin"], REMIX.origin);
        assert_eq!(headers[REFERER], MUSIC_REFERER);
        assert_eq!(headers["x-youtube-client-name"], REMIX.id);
        assert_eq!(headers["x-youtube-client-version"], REMIX.version);
        assert_eq!(headers["x-goog-visitor-id"], "CgtTest%3D");
        assert_eq!(headers["x-goog-upload-protocol"], "resumable");
        assert_eq!(headers["x-goog-authuser"], "2");
        assert!(headers.contains_key("authorization"));
    }
}
