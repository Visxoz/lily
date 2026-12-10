//! Offline artwork and lyrics cache for YouTube songs matched to local files,
//! falling back to embedded file covers when YouTube artwork is absent or offline.

use std::{
    collections::HashSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use super::tags::{self, MAX_COVER_BYTES};
use crate::{api::Lyrics, images, settings};

/// Saved lyrics run to a few KB; anything past this isn't ours.
const LYRICS_MAX: u64 = 4 << 20;

/// Offline cover and lyrics store under `%APPDATA%\Lily\local-cache\`.
#[derive(Debug, Clone)]
pub struct LocalCache {
    dir: PathBuf,
}

impl Default for LocalCache {
    fn default() -> Self {
        Self::new(settings::data_dir().join("local-cache"))
    }
}

impl LocalCache {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn cover_path(&self, video_id: &str) -> Option<PathBuf> {
        crate::api::is_video_id(video_id).then(|| self.dir.join(format!("{video_id}.jpg")))
    }

    pub fn lyrics_path(&self, video_id: &str) -> Option<PathBuf> {
        crate::api::is_video_id(video_id).then(|| self.dir.join(format!("{video_id}.lyrics.json")))
    }

    fn write_cover(&self, path: &Path, bytes: &[u8]) -> bool {
        let saved =
            std::fs::create_dir_all(&self.dir).and_then(|()| settings::write_atomic(path, bytes));
        if let Err(e) = &saved {
            log::warn!("could not keep offline cover for local match: {e}");
        }
        saved.is_ok()
    }

    /// Saves `bytes` as `video_id`'s offline cover after verifying size and dimensions.
    #[cfg(test)]
    pub fn keep_cover(&self, video_id: &str, bytes: &[u8]) -> bool {
        let Some(path) = self.cover_path(video_id) else {
            return false;
        };
        if bytes.is_empty()
            || bytes.len() > MAX_COVER_BYTES
            || images::valid_image_dimensions(bytes).is_none()
        {
            return false;
        }
        self.write_cover(&path, bytes)
    }

    /// Keeps YouTube's artwork if valid, else falls back to `local_file`'s embedded cover.
    pub fn keep_cover_or_embedded(
        &self,
        video_id: &str,
        youtube: Option<&[u8]>,
        local_file: &Path,
    ) -> bool {
        let Some(path) = self.cover_path(video_id) else {
            return false;
        };
        if let Some(bytes) = youtube
            && !bytes.is_empty()
            && bytes.len() <= MAX_COVER_BYTES
            && images::valid_image_dimensions(bytes).is_some()
            && self.write_cover(&path, bytes)
        {
            return true;
        }
        // `tags::cover` already verified byte cap and dimensions.
        tags::cover(local_file).is_some_and(|embedded| self.write_cover(&path, &embedded))
    }

    /// Reads `video_id`'s cached cover, falling back to `local_file`'s embedded cover when absent.
    pub fn read_cover(&self, video_id: &str, local_file: Option<&Path>) -> Option<Vec<u8>> {
        if let Some(path) = self.cover_path(video_id)
            && let Ok(file) = File::open(path)
        {
            let mut bytes = Vec::new();
            if file
                .take(MAX_COVER_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .is_ok()
                && bytes.len() <= MAX_COVER_BYTES
                && images::valid_image_dimensions(&bytes).is_some()
            {
                return Some(bytes);
            }
        }
        local_file.and_then(tags::cover)
    }

    /// Saves a matched song's lyrics as JSON for offline playback.
    pub fn keep_lyrics(&self, video_id: &str, lyrics: &[Lyrics]) -> bool {
        let Some(path) = self.lyrics_path(video_id) else {
            return false;
        };
        if std::fs::create_dir_all(&self.dir).is_err() {
            return false;
        }
        settings::save_json(&path, &lyrics, "matched local file lyrics")
    }

    /// Reads `video_id`'s cached lyrics, checking limits against hand edits.
    pub fn read_lyrics(&self, video_id: &str) -> Option<Vec<Lyrics>> {
        let path = self.lyrics_path(video_id)?;
        let mut found: Vec<Lyrics> = settings::read_json_within(&path, LYRICS_MAX)?;
        found.retain(Lyrics::within_limits);
        (!found.is_empty()).then_some(found)
    }

    pub fn remove(&self, video_id: &str) {
        if let Some(path) = self.cover_path(video_id) {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.lyrics_path(video_id) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Drops cached covers, lyrics or stale `.tmp` files not in `keep`.
    pub fn keep_only(&self, keep: &HashSet<String>) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(".tmp") {
                let _ = std::fs::remove_file(path);
                continue;
            }
            let id = name
                .strip_suffix(".lyrics.json")
                .or_else(|| name.strip_suffix(".jpg"));
            if id.is_some_and(|id| !keep.contains(id)) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png() -> Vec<u8> {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            8,
            8,
            image::Rgb([20, 120, 220]),
        ));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn flac_with_picture(picture: &[u8]) -> Vec<u8> {
        let mut bytes = crate::local::tests::flac(&[0; crate::local::tests::FLAC_BLOCK], &[]);
        // Clear last-metadata-block bit on STREAMINFO and splice a PICTURE block before frames.
        bytes[4] &= 0x7F;
        let mime = b"image/png";
        let mut body = Vec::new();
        body.extend(3u32.to_be_bytes()); // FrontCover
        body.extend((mime.len() as u32).to_be_bytes());
        body.extend(mime);
        body.extend(0u32.to_be_bytes()); // description
        body.extend([0u8; 16]); // width, height, depth, colours
        body.extend((picture.len() as u32).to_be_bytes());
        body.extend(picture);
        let mut block = vec![0x86]; // last + PICTURE (6)
        block.extend(&(body.len() as u32).to_be_bytes()[1..]);
        block.extend(body);
        bytes.splice(
            crate::local::tests::FLAC_HEAD..crate::local::tests::FLAC_HEAD,
            block,
        );
        bytes
    }

    #[test]
    fn caches_cover_and_lyrics_and_falls_back_to_embedded_cover() {
        let dir = std::env::temp_dir().join(format!("lily-local-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cache = LocalCache::new(dir.join("cache"));
        let png = tiny_png();
        let flac_path = dir.join("song.flac");
        std::fs::write(&flac_path, flac_with_picture(&png)).unwrap();

        let id = "dQw4w9WgXcQ";
        assert!(!cache.keep_cover("../bad", &png));
        assert!(!cache.keep_cover(id, b"not an image"));
        // Missing cached cover falls back directly to embedded FLAC cover.
        assert_eq!(
            cache.read_cover(id, Some(&flac_path)).as_deref(),
            Some(png.as_slice())
        );
        // Keeping with absent YouTube art stores the embedded cover offline.
        assert!(cache.keep_cover_or_embedded(id, None, &flac_path));
        assert_eq!(cache.read_cover(id, None).as_deref(), Some(png.as_slice()));

        let stored = vec![Lyrics::plain(
            "Line one\nLine two",
            "Source: YouTube".into(),
        )];
        assert!(cache.keep_lyrics(id, &stored));
        assert_eq!(cache.read_lyrics(id), Some(stored));

        let other = "abcdefghijk";
        assert!(cache.keep_cover(other, &png));
        let stray_tmp = dir.join("cache").join("stray.0.tmp");
        std::fs::write(&stray_tmp, b"partial").unwrap();
        cache.keep_only(&HashSet::from([id.to_owned()]));
        assert!(cache.read_cover(id, None).is_some());
        assert_eq!(cache.read_cover(other, None), None, "stale cover swept");
        assert!(!stray_tmp.exists(), "stale .tmp swept");
        assert!(
            !cache.keep_cover_or_embedded("../bad", None, &flac_path),
            "invalid id rejected before probing"
        );
        // Oversized cached cover is rejected on both write and read.
        let huge = vec![0u8; MAX_COVER_BYTES + 1];
        assert!(!cache.keep_cover(other, &huge));
        std::fs::write(cache.cover_path(other).unwrap(), &huge).unwrap();
        assert_eq!(cache.read_cover(other, None), None);

        cache.remove(id);
        assert_eq!(cache.read_cover(id, None), None);
        assert_eq!(cache.read_lyrics(id), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
