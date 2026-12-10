//! Artists a community list names as making AI-generated music, kept for a
//! day in the data folder. Nothing is fetched or read until `load` is called.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    http::{ConditionalReply, conditional_get, github_client},
    settings::{Listed, data_dir, read_etag, time_left, touch, write_atomic, write_etag},
};

const URL: &str =
    "https://raw.githubusercontent.com/CennoxX/spotify-ai-blocker/main/SpotifyAiArtists.csv";

/// A copy this old is asked for again.
pub const FRESH_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// Automatic refreshes defer this long while on a metered connection.
const METERED_DEFER: Duration = Duration::from_secs(60 * 60);

/// Caps a bad answer well past the list's size today.
const LIMIT: usize = 2 << 20;

/// Fewer is a cut-off or wrong answer, which never replaces a good copy.
const MIN_NAMES: usize = 100;

fn path() -> PathBuf {
    data_dir().join("ai-artists.csv")
}

/// The copy kept while under a day old, or however old while none is `held`,
/// else a fresh one. With when to fetch next: at once past a day old.
pub async fn load(held: bool) -> Result<(Listed, Duration), String> {
    // Off Tokio's workers, as a sleeping disk can take a while.
    let due = tokio::task::spawn_blocking(kept_due).await.ok().flatten();
    if (due.is_some() || !held)
        && let Some(listed) = read_kept().await
    {
        return Ok((listed, due.unwrap_or_default()));
    }
    // Skip automatic background refreshes on metered networks; first load still runs.
    if held && crate::platform::network::metered() {
        return match read_kept().await {
            Some(listed) => Ok((listed, METERED_DEFER)),
            None => Err("skipped AI artists refresh on a metered connection".to_owned()),
        };
    }
    let existing = tokio::task::spawn_blocking(read_kept_with_etag)
        .await
        .ok()
        .flatten();
    let etag = existing.as_ref().and_then(|(_, tag)| tag.as_deref());
    let reply = fetch_conditional(etag).await?;
    let existing_listed = existing.map(|(listed, _)| listed);
    let listed = tokio::task::spawn_blocking(move || apply_reply(&path(), reply, existing_listed))
        .await
        .map_err(|e| format!("the list of AI artists: {e}"))??;
    Ok((listed, FRESH_FOR))
}

/// When the copy kept is due, or none once it is.
fn kept_due() -> Option<Duration> {
    due_after(time_left(&path(), FRESH_FOR))
}

/// A copy within a minute of lapsing is due now, so the timer never wakes to
/// one still fresh.
fn due_after(left: Duration) -> Option<Duration> {
    (left > Duration::from_secs(60)).then_some(left)
}

async fn read_kept() -> Option<Listed> {
    let read = || parse(&std::fs::read_to_string(path()).ok()?);
    tokio::task::spawn_blocking(read).await.ok().flatten()
}

fn read_kept_with_etag() -> Option<(Listed, Option<String>)> {
    let path = path();
    let listed = parse(&std::fs::read_to_string(&path).ok()?)?;
    Some((listed, read_etag(&path)))
}

async fn fetch_conditional(etag: Option<&str>) -> Result<ConditionalReply, String> {
    conditional_get(github_client().get(URL), etag, LIMIT)
        .await
        .map_err(|e| format!("the list of AI artists: {e}"))
}

fn apply_reply(
    path: &Path,
    reply: ConditionalReply,
    existing: Option<Listed>,
) -> Result<Listed, String> {
    match reply {
        ConditionalReply::NotModified { etag } => {
            let Some(listed) = existing else {
                return Err("the list of AI artists returned 304 without a cached copy".to_owned());
            };
            touch(path);
            if let Some(tag) = etag {
                write_etag(path, Some(&tag));
            }
            Ok(listed)
        }
        ConditionalReply::Modified { bytes, etag } => {
            // Validate UTF-8 and CSV rows before touching the copy on disk.
            let listed = std::str::from_utf8(&bytes)
                .ok()
                .and_then(parse)
                .ok_or_else(|| "the list of AI artists did not read".to_owned())?;
            match write_atomic(path, &bytes) {
                Ok(()) => write_etag(path, etag.as_deref()),
                Err(e) => log::warn!("could not save the list of AI artists: {e}"),
            }
            Ok(listed)
        }
    }
}

fn parse(csv: &str) -> Option<Listed> {
    let listed: Listed = names(csv).collect();
    (listed.len() >= MIN_NAMES).then_some(listed)
}

/// `artist,id` lines under a header, the ID Spotify's; split at the last
/// comma, as a name may hold one.
fn names(csv: &str) -> impl Iterator<Item = &str> {
    (csv.lines().skip(1))
        .filter_map(|line| Some(line.rsplit_once(',')?.0.trim()))
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_names_but_never_a_short_list() {
        let csv = "artist,id\n Aria Vale\u{3000},1a\nSmith, Jones,2b\n,3c\nno id\r\nLast,4d\n";
        assert_eq!(
            names(csv).collect::<Vec<_>>(),
            ["Aria Vale", "Smith, Jones", "Last"]
        );
        assert!(parse(csv).is_none(), "too few to trust");
        let long: String = std::iter::once("artist,id\n".to_owned())
            .chain((0..MIN_NAMES).map(|n| format!("Artist {n},{n}\n")))
            .collect();
        assert_eq!(parse(&long).map(|l| l.len()), Some(MIN_NAMES));
    }

    #[test]
    fn a_kept_copy_is_due_within_a_minute_of_lapsing() {
        let hour = Duration::from_secs(60 * 60);
        assert_eq!(due_after(hour), Some(hour));
        assert_eq!(due_after(Duration::from_secs(30)), None);
        assert_eq!(due_after(Duration::ZERO), None, "lapsed or missing");
    }

    #[test]
    fn conditional_reply_validates_before_writing_and_handles_304() {
        use std::time::UNIX_EPOCH;

        let dir = std::env::temp_dir().join(format!("lily-ai-artists-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ai-artists.csv");

        let make_csv = |prefix: &str| -> String {
            std::iter::once("artist,id\n".to_owned())
                .chain((0..MIN_NAMES).map(|n| format!("{prefix} {n},{n}\n")))
                .collect()
        };
        let csv1 = make_csv("Bot");
        let csv2 = make_csv("Synth");

        let listed = apply_reply(
            &path,
            ConditionalReply::Modified {
                bytes: csv1.clone().into_bytes(),
                etag: Some("\"v1\"".into()),
            },
            None,
        )
        .unwrap();
        assert_eq!(listed.len(), MIN_NAMES);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), csv1);
        assert_eq!(read_etag(&path).as_deref(), Some("\"v1\""));

        // Invalid payload must not replace the valid file or sidecar ETag.
        assert!(
            apply_reply(
                &path,
                ConditionalReply::Modified {
                    bytes: b"artist,id\nToo Short,1\n".to_vec(),
                    etag: Some("\"bad\"".into()),
                },
                Some(listed.clone()),
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), csv1);
        assert_eq!(read_etag(&path).as_deref(), Some("\"v1\""));

        // 304 touches mtime and keeps existing ETag when server omits one.
        let old = UNIX_EPOCH + Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let same = apply_reply(
            &path,
            ConditionalReply::NotModified { etag: None },
            Some(listed.clone()),
        )
        .unwrap();
        assert_eq!(same.len(), MIN_NAMES);
        assert!(std::fs::metadata(&path).unwrap().modified().unwrap() > old);
        assert_eq!(read_etag(&path).as_deref(), Some("\"v1\""));

        // 304 with a new ETag updates the sidecar.
        let _ = apply_reply(
            &path,
            ConditionalReply::NotModified {
                etag: Some("\"v2\"".into()),
            },
            Some(listed.clone()),
        )
        .unwrap();
        assert_eq!(read_etag(&path).as_deref(), Some("\"v2\""));

        // 200 without an ETag clears any stale sidecar.
        let _ = apply_reply(
            &path,
            ConditionalReply::Modified {
                bytes: csv2.clone().into_bytes(),
                etag: None,
            },
            Some(listed),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), csv2);
        assert_eq!(read_etag(&path), None);

        // 304 without a cached list fails cleanly.
        assert!(apply_reply(&path, ConditionalReply::NotModified { etag: None }, None).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `cargo test --locked live_list_still_reads -- --ignored`
    #[tokio::test]
    #[ignore = "fetches the list from GitHub"]
    async fn live_list_still_reads() {
        let ConditionalReply::Modified { bytes, .. } = fetch_conditional(None).await.unwrap()
        else {
            panic!("unexpected 304 without an ETag");
        };
        let listed = parse(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert!(listed.len() > 1_000, "{} names", listed.len());
    }
}
