//! Loads artwork off the UI thread and caches decoded images on it.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use slint::{Color, Image};
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch},
    task::AbortHandle,
};

mod colour;
mod disk;

pub(crate) use colour::valid_image_dimensions;
use colour::{Decoded, decode, downscale, look_for_edge};
pub use colour::{frost_from_rgba, frost_scrim, look_from_rgba, readable, vivid};
pub use disk::prune_disk;
use disk::{disk_dir, disk_name, read as read_disk, save};

// Logical sizes artwork is drawn at.
pub const ROW: u32 = 48;
pub const PLAYER: u32 = 64;
pub const TOP: u32 = 96;
pub const CARD: u32 = 176;
pub const HEADER: u32 = 232;
pub const BANNER: u32 = 360;
pub const COVER: u32 = 560;
pub const AVATAR: u32 = 26;

/// Decoded artwork kept for reuse, in bytes. Images still on screen stay
/// alive regardless, as Slint holds its own reference.
const CACHE_BUDGET: usize = 32 * 1024 * 1024;
/// The budget while the window is hidden, when nothing draws artwork: the
/// latest few songs' player art, which plays on in the tray brings.
const HIDDEN_BUDGET: usize = 2 * 1024 * 1024;
/// Covers, very wide banners, and headers from 225% scale (cards from 300%):
/// dropped once unused for `LARGE_UNUSED_FOR`, even under the budget.
const LARGE: usize = 1024 * 1024;
const LARGE_UNUSED_FOR: Duration = Duration::from_secs(5 * 60);
/// Thumbnails are a few KB each and share HTTP/2 connections, so a page's
/// worth is fetched widely in parallel.
const PARALLEL_FETCHES: usize = 16;
/// Low-concurrency lane so background prefetch never starves on-demand visible art.
const PREFETCH_SLOTS: usize = 4;

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
    /// Images being fetched, with whoever else is waiting for each.
    static PENDING: RefCell<HashMap<String, Vec<oneshot::Sender<Option<Image>>>>> =
        RefCell::new(HashMap::new());
    /// Window scale factor, so artwork decodes at the size it is drawn.
    static SCALE: Cell<f32> = const { Cell::new(1.0) };
}

pub fn set_scale(scale: f32) {
    SCALE.with(|s| s.set(scale.clamp(1.0, 4.0)));
}

/// Shrinks the cache to `HIDDEN_BUDGET` while the window is hidden, and lets
/// it grow again once shown. `App::hide_art` lets the page's and the queue's
/// models go of theirs first, so they go too, to be read from disk again.
pub fn set_hidden(hidden: bool) {
    CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        cache.budget = if hidden { HIDDEN_BUDGET } else { CACHE_BUDGET };
        cache.shrink();
    });
}

#[derive(Default)]
struct Backdrops {
    player: Option<Image>,
    header: Option<Image>,
}

impl Backdrops {
    fn get(&self, edge: u32) -> Option<&Image> {
        match edge {
            PLAYER => self.player.as_ref(),
            HEADER => self.header.as_ref(),
            _ => None,
        }
    }

    fn set(&mut self, edge: u32, image: Image) {
        match edge {
            PLAYER => self.player = Some(image),
            HEADER => self.header = Some(image),
            _ => {}
        }
    }
}

struct Cache {
    images: HashMap<String, Cached>,
    accents: HashMap<String, Color>,
    backdrops: HashMap<String, Backdrops>,
    bytes: usize,
    budget: usize,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            images: HashMap::new(),
            accents: HashMap::new(),
            backdrops: HashMap::new(),
            bytes: 0,
            budget: CACHE_BUDGET,
        }
    }
}

struct Cached {
    image: Image,
    bytes: usize,
    used: Instant,
}

impl Cache {
    /// Marks `key` as just used, so eviction keeps it longest.
    fn used(&mut self, key: &str, now: Instant) -> Option<&Image> {
        let entry = self.images.get_mut(key)?;
        entry.used = now;
        Some(&entry.image)
    }

    /// Finds any already-decoded larger square tier for `canonical` without
    /// refreshing its recency timestamp.
    fn larger_cached(&self, canonical: &str, tier: u32) -> Option<Image> {
        larger_tiers(tier)
            .find_map(|larger| self.images.get(&square_key(canonical, larger)))
            .map(|entry| entry.image.clone())
    }

    /// Computes accent/backdrop lazily when a plain edge (`ROW`/`CARD`) loaded
    /// the same canonical tier before `PLAYER`/`HEADER` asked for its colours.
    fn ensure_look(&mut self, key: &str, edge: u32) {
        let need_accent =
            matches!(edge, PLAYER | HEADER | BANNER) && !self.accents.contains_key(key);
        let need_backdrop = matches!(edge, PLAYER | HEADER)
            && self.backdrops.get(key).and_then(|b| b.get(edge)).is_none();
        if !need_accent && !need_backdrop {
            return;
        }
        let Some(rgba) = self.images.get(key).and_then(|e| e.image.to_rgba8()) else {
            return;
        };
        if let Some((accent, backdrop)) = look_for_edge(&rgba, edge) {
            if let Some(accent) = accent {
                self.accents.insert(key.to_owned(), accent);
            }
            if let Some(backdrop) = backdrop {
                self.backdrops
                    .entry(key.to_owned())
                    .or_default()
                    .set(edge, Image::from_rgba8(backdrop));
            }
        }
    }

    fn insert(&mut self, key: String, image: Image, now: Instant) {
        let size = image.size();
        let bytes = size.width as usize * size.height as usize * 4;
        self.bytes += bytes;
        let entry = Cached {
            image,
            bytes,
            used: now,
        };
        if let Some(old) = self.images.insert(key, entry) {
            self.bytes -= old.bytes;
        }
        // On insert, which each new song's art brings, so a cover opened once
        // doesn't pin megabytes for days.
        self.evict(|e| e.bytes >= LARGE && now.duration_since(e.used) > LARGE_UNUSED_FOR);
        self.shrink();
    }

    /// Drops the least recently used images once over budget, down to 7/8 of
    /// it, so a full cache sorts once per few hundred thumbnails rather than on
    /// every one. Sorted only when over, so a hit (per row on scroll) stays one write.
    fn shrink(&mut self) {
        if self.bytes <= self.budget {
            return;
        }
        let mut ages: Vec<_> = self.images.values().map(|e| (e.used, e.bytes)).collect();
        ages.sort_unstable_by_key(|&(used, _)| used);
        let mut excess = self.bytes - self.budget / 8 * 7;
        let cutoff = ages.into_iter().find_map(|(used, bytes)| {
            excess = excess.saturating_sub(bytes);
            (excess == 0).then_some(used)
        });
        if let Some(cutoff) = cutoff {
            self.evict(|e| e.used <= cutoff);
        }
    }

    /// Drops every image `stale` picks, with its accent and backdrop.
    fn evict(&mut self, stale: impl Fn(&Cached) -> bool) {
        let Self {
            images,
            accents,
            backdrops,
            bytes,
            ..
        } = self;
        images.retain(|key, e| {
            if !stale(e) {
                return true;
            }
            *bytes -= e.bytes;
            accents.remove(key);
            backdrops.remove(key);
            false
        });
    }
}

/// Song rows ask once on screen, after a page's cards are queued, so they
/// get their own downloads rather than wait behind every card.
fn permits(edge: u32) -> &'static Arc<Semaphore> {
    static ROWS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    static OTHERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let pool = if edge == ROW { &ROWS } else { &OTHERS };
    pool.get_or_init(|| Arc::new(Semaphore::new(PARALLEL_FETCHES)))
}

fn prefetch_permits() -> &'static Arc<Semaphore> {
    static PREFETCH: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PREFETCH.get_or_init(|| Arc::new(Semaphore::new(PREFETCH_SLOTS)))
}

fn in_flight() -> &'static Mutex<HashMap<String, watch::Receiver<bool>>> {
    static IN_FLIGHT: OnceLock<Mutex<HashMap<String, watch::Receiver<bool>>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(Default::default)
}

/// Removes `url` from `in_flight` and wakes waiters even if the download task aborts.
struct InFlightGuard {
    url: String,
    tx: watch::Sender<bool>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        in_flight()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.url);
        let _ = self.tx.send(true);
    }
}

enum Claim {
    Owned(InFlightGuard),
    Wait(watch::Receiver<bool>),
}

fn claim_in_flight(url: &str) -> Claim {
    let mut map = in_flight().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(rx) = map.get(url) {
        return Claim::Wait(rx.clone());
    }
    let (tx, rx) = watch::channel(false);
    map.insert(url.to_owned(), rx);
    Claim::Owned(InFlightGuard {
        url: url.to_owned(),
        tx,
    })
}

/// Returns a cached image without fetching. `edge` is in logical pixels.
pub fn cached(url: &str, edge: u32) -> Option<Image> {
    cached_key(&key(url, edge))
}

fn cached_key(key: &str) -> Option<Image> {
    CACHE.with(|c| c.borrow_mut().used(key, Instant::now()).cloned())
}

/// The cached artwork for `url`, or an empty image, which the UI shows as a
/// placeholder until it loads.
pub fn cached_or_empty(url: Option<&str>, edge: u32) -> Image {
    url.and_then(|url| cached(url, edge)).unwrap_or_default()
}

/// A colour from the artwork for backgrounds behind it, once loaded.
pub fn accent(url: &str, edge: u32) -> Option<Color> {
    let key = key(url, edge);
    CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        cache.ensure_look(&key, edge);
        cache.accents.get(&key).copied()
    })
}

/// What is drawn behind artwork at `edge`, once loaded: the player's colours
/// where they sit, or a page header's blurred copy.
pub fn backdrop(url: &str, edge: u32) -> Option<Image> {
    let key = key(url, edge);
    CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        cache.ensure_look(&key, edge);
        cache.backdrops.get(&key).and_then(|b| b.get(edge)).cloned()
    })
}

/// Rounds a banner dimension up to a 64 px step, clamped to `64..=2048`.
fn quantise_banner(pixels: u32) -> u32 {
    pixels.clamp(64, 2048).div_ceil(64) * 64
}

/// Quantised `(width, height)` for a banner drawn at `pixels` physical height.
fn banner_size(pixels: u32) -> (u32, u32) {
    (
        quantise_banner(pixels.saturating_mul(4)),
        quantise_banner(pixels),
    )
}

fn square_key(canonical: &str, tier: u32) -> String {
    format!("{tier}:{canonical}")
}

fn key_for(url: &str, edge: u32, pixels: u32) -> String {
    let canon = crate::api::canonical_key(url);
    if edge == BANNER {
        let (w, h) = banner_size(pixels);
        format!("banner:{w}x{h}:{canon}")
    } else {
        square_key(&canon, crate::api::snap_artwork_tier(pixels))
    }
}

fn key(url: &str, edge: u32) -> String {
    key_for(url, edge, physical(edge))
}

/// Larger canonical square tiers above `tier`, smallest first.
fn larger_tiers(tier: u32) -> impl Iterator<Item = u32> {
    crate::api::ARTWORK_TIERS
        .into_iter()
        .filter(move |&candidate| candidate > tier)
}

/// URL requested from the CDN and disk cache for `url` at `edge` and `pixels`.
fn request_url(url: &str, edge: u32, pixels: u32) -> String {
    if edge == BANNER {
        let (w, h) = banner_size(pixels);
        crate::api::cropped(url, w, h)
    } else {
        crate::api::resize_thumb(url, crate::api::snap_artwork_tier(pixels))
    }
}

fn physical(edge: u32) -> u32 {
    (edge as f32 * SCALE.with(Cell::get)).round() as u32
}

/// Fetches `url` at `edge` logical pixels, on the UI thread. Requests for an
/// image already on its way share it; one no longer `wanted` by anyone is
/// skipped when its turn comes, as a page's art is once the page is left.
pub async fn load(
    rt: &Handle,
    url: &str,
    edge: u32,
    wanted: impl FnOnce() -> bool,
) -> Option<Image> {
    let pixels = physical(edge);
    let key = key_for(url, edge, pixels);
    if let Some(image) = cached_key(&key) {
        return Some(image);
    }
    let waiting = PENDING.with(|p| {
        let mut pending = p.borrow_mut();
        match pending.get_mut(&key) {
            Some(waiters) => {
                let (tx, rx) = oneshot::channel();
                waiters.push(tx);
                Some(rx)
            }
            None => {
                pending.insert(key.clone(), Vec::new());
                None
            }
        }
    });
    if let Some(rx) = waiting {
        return rx.await.ok().flatten();
    }

    // Large single images skip the queue rather than wait behind thumbnails.
    // The permit is taken here so `wanted` is checked before downloading.
    let permit = if matches!(edge, PLAYER | HEADER | BANNER | COVER) {
        None
    } else {
        Arc::clone(permits(edge)).acquire_owned().await.ok()
    };
    let alone = PENDING.with(|p| p.borrow().get(&key).is_some_and(Vec::is_empty));
    let fetched = if alone && !wanted() {
        None
    } else if edge != BANNER
        && let Some(rgba) = {
            let tier = crate::api::snap_artwork_tier(pixels);
            let canon = crate::api::canonical_key(url);
            CACHE
                .with(|c| c.borrow().larger_cached(&canon, tier))
                .and_then(|img| img.to_rgba8())
        }
    {
        // Reuse the larger in-memory tier locally instead of touching disk or wire.
        drop(permit);
        let tier = crate::api::snap_artwork_tier(pixels);
        rt.spawn_blocking(move || downscale(&rgba, tier, edge))
            .await
            .ok()
            .flatten()
    } else {
        fetch(rt, url.to_owned(), edge, pixels, permit).await
    };
    let image = fetched.map(|(buffer, accent, backdrop)| {
        let image = Image::from_rgba8(buffer);
        CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            if let Some(accent) = accent {
                cache.accents.insert(key.clone(), accent);
            }
            if let Some(backdrop) = backdrop {
                cache
                    .backdrops
                    .entry(key.clone())
                    .or_default()
                    .set(edge, Image::from_rgba8(backdrop));
            }
            cache.insert(key.clone(), image.clone(), Instant::now());
        });
        image
    });
    let waiters = PENDING.with(|p| p.borrow_mut().remove(&key));
    for tx in waiters.into_iter().flatten() {
        let _ = tx.send(image.clone());
    }
    image
}

/// True when `req_url` or any larger canonical square tier already sits on disk.
fn disk_has_tier(dir: &Path, raw_url: &str, req_url: &str, tier: u32) -> bool {
    if dir.join(disk_name(req_url)).is_file() {
        return true;
    }
    larger_tiers(tier).any(|larger| {
        let larger_url = crate::api::resize_thumb(raw_url, larger);
        larger_url != req_url && dir.join(disk_name(&larger_url)).is_file()
    })
}

/// Warms `url` at logical square `edge` into the disk cache using the prefetch lane,
/// returning `None` on a RAM hit, in-flight download, or disallowed host.
pub fn prefetch(rt: &Handle, url: &str, edge: u32) -> Option<AbortHandle> {
    let tier = crate::api::snap_artwork_tier(physical(edge));
    let canon = crate::api::canonical_key(url);
    let key = square_key(&canon, tier);
    let in_ram = CACHE.with(|c| {
        let cache = c.borrow();
        cache.images.contains_key(&key) || cache.larger_cached(&canon, tier).is_some()
    });
    if in_ram || PENDING.with(|p| p.borrow().contains_key(&key)) {
        return None;
    }
    if crate::downloads::cover(url).is_some() || crate::local::owns(url.as_ref()) {
        return None;
    }
    let req_url = crate::api::resize_thumb(url, tier);
    if !crate::http::allowed(&req_url) {
        return None;
    }
    if in_flight()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(&req_url)
    {
        return None;
    }
    let raw_url = url.to_owned();
    let task = rt.spawn(async move {
        // Acquire the 4-slot prefetch lane before the shared pool so visible art keeps priority.
        let Ok(_prefetch_permit) = Arc::clone(prefetch_permits()).acquire_owned().await else {
            return;
        };
        let on_disk = tokio::task::spawn_blocking({
            let raw_url = raw_url.clone();
            let req_url = req_url.clone();
            move || disk_has_tier(disk_dir(), &raw_url, &req_url, tier)
        })
        .await
        .unwrap_or(false);
        if on_disk {
            return;
        }
        let Ok(_other_permit) = Arc::clone(permits(CARD)).acquire_owned().await else {
            return;
        };
        let Claim::Owned(_guard) = claim_in_flight(&req_url) else {
            return;
        };
        let Ok(response) = crate::http::client()
            .get(&req_url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .and_then(|r| r.error_for_status())
        else {
            return;
        };
        let Ok(bytes) = response.bytes().await else {
            return;
        };
        let valid = tokio::task::spawn_blocking({
            let bytes = bytes.clone();
            move || valid_image_dimensions(&bytes).is_some()
        })
        .await
        .unwrap_or(false);
        if !valid {
            return;
        }
        // Finish the disk write before dropping `_guard` so waiting visible loads hit disk.
        let _ = tokio::task::spawn_blocking(move || save(disk_dir(), &req_url, &bytes)).await;
    });
    Some(task.abort_handle())
}

/// Reads `req_url` or any larger cached square tier from `dir`, downscaling locally.
fn read_disk_tier(
    dir: &Path,
    raw_url: &str,
    req_url: &str,
    edge: u32,
    target: u32,
) -> Option<Decoded> {
    if let Some(bytes) = read_disk(dir, req_url)
        && let Some(decoded) = decode(&bytes, target, edge)
    {
        return Some(decoded);
    }
    if edge == BANNER {
        return None;
    }
    for larger in larger_tiers(target) {
        let larger_url = crate::api::resize_thumb(raw_url, larger);
        if larger_url != req_url
            && let Some(bytes) = read_disk(dir, &larger_url)
            && let Some(decoded) = decode(&bytes, target, edge)
        {
            return Some(decoded);
        }
    }
    None
}

async fn fetch(
    rt: &Handle,
    url: String,
    edge: u32,
    pixels: u32,
    permit: Option<OwnedSemaphorePermit>,
) -> Option<Decoded> {
    let target = if edge == BANNER {
        banner_size(pixels).1
    } else {
        crate::api::snap_artwork_tier(pixels)
    };
    // A download's cover, or a local file's own. Any other path fails the
    // host check below.
    let file = crate::downloads::cover(&url)
        .or_else(|| crate::local::owns(url.as_ref()).then(|| url.clone().into()));
    if let Some(file) = file {
        // A file's own picture decodes at full size before scaling, tens of
        // MB for a large one, so only a couple at once.
        static FILES: OnceLock<Arc<Semaphore>> = OnceLock::new();
        let files = FILES.get_or_init(|| Arc::new(Semaphore::new(2)));
        let decoding = Arc::clone(files).acquire_owned().await.ok();
        return rt
            .spawn_blocking(move || {
                let _permits = (permit, decoding);
                decode(&crate::local::artwork(&file)?, target, edge)
            })
            .await
            .ok()?;
    }
    let req_url = request_url(&url, edge, pixels);
    if !crate::http::allowed(&req_url) {
        log::debug!("skipped artwork from a host YouTube does not use");
        return None;
    }
    rt.spawn(async move {
        let _permit = permit;
        let kept = tokio::task::spawn_blocking({
            let url = url.clone();
            let req_url = req_url.clone();
            move || read_disk_tier(disk_dir(), &url, &req_url, edge, target)
        });
        if let Ok(Some(decoded)) = kept.await {
            return Some(decoded);
        }
        // If a background prefetch is already downloading this URL, wait for its disk write.
        let guard = match claim_in_flight(&req_url) {
            Claim::Owned(guard) => Some(guard),
            Claim::Wait(mut rx) => {
                let _ = rx.wait_for(|&done| done).await;
                let kept = tokio::task::spawn_blocking({
                    let url = url.clone();
                    let req_url = req_url.clone();
                    move || read_disk_tier(disk_dir(), &url, &req_url, edge, target)
                });
                if let Ok(Some(decoded)) = kept.await {
                    return Some(decoded);
                }
                match claim_in_flight(&req_url) {
                    Claim::Owned(guard) => Some(guard),
                    Claim::Wait(_) => None,
                }
            }
        };
        let bytes = crate::http::client()
            .get(&req_url)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .ok()?
            .bytes()
            .await
            .ok()?;
        let decoded = tokio::task::spawn_blocking({
            let bytes = bytes.clone();
            move || decode(&bytes, target, edge)
        })
        .await
        .ok()??;
        // Only bytes that decoded are kept, and after the image is on its way.
        tokio::task::spawn_blocking(move || {
            save(disk_dir(), &req_url, &bytes);
            drop(guard);
        });
        Some(decoded)
    })
    .await
    .ok()?
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::SharedPixelBuffer;

    fn blank(edge: u32) -> Image {
        Image::from_rgba8(SharedPixelBuffer::new(edge, edge))
    }

    #[test]
    fn evicts_the_least_recently_used() {
        let mut cache = Cache::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        // Eight 4 MB images fill the budget exactly.
        for i in 0..8 {
            cache.insert(i.to_string(), blank(1024), at(i));
        }
        cache.insert("7".into(), blank(1024), at(7));
        assert_eq!(cache.bytes, CACHE_BUDGET, "a key put in again counts once");
        assert!(cache.used("0", at(8)).is_some());
        cache.accents.insert("1".into(), Color::default());
        cache
            .backdrops
            .entry("1".into())
            .or_default()
            .set(PLAYER, blank(4));
        cache.insert("8".into(), blank(1024), at(9));
        assert!(cache.images.contains_key("0"), "used most recently but one");
        assert!(!cache.images.contains_key("1"), "the least recently used");
        assert!(
            !cache.images.contains_key("2"),
            "down to the low-water mark"
        );
        assert!(cache.images.contains_key("3"));
        assert!(!cache.accents.contains_key("1") && !cache.backdrops.contains_key("1"));
        assert_eq!(cache.bytes, CACHE_BUDGET / 8 * 7);
    }

    #[test]
    fn keeps_little_while_hidden() {
        let mut cache = Cache::default();
        let start = Instant::now();
        // 1 MB each, at 512 by 512.
        for i in 0..8 {
            cache.insert(i.to_string(), blank(512), start + Duration::from_secs(i));
        }
        cache.budget = HIDDEN_BUDGET;
        cache.shrink();
        let kept: Vec<_> = (0..8)
            .filter(|i| cache.images.contains_key(&i.to_string()))
            .collect();
        assert_eq!(kept, [7], "the latest, within 7/8 of 2 MB");
        cache.budget = CACHE_BUDGET;
        cache.insert("8".into(), blank(512), start + Duration::from_secs(8));
        assert_eq!(cache.images.len(), 2, "grows again once shown");
    }

    #[test]
    fn drops_large_images_left_unused() {
        let mut cache = Cache::default();
        let start = Instant::now();
        cache.insert("cover".into(), blank(512), start);
        cache.insert("kept cover".into(), blank(512), start);
        cache.insert("row".into(), blank(48), start);
        let later = start + LARGE_UNUSED_FOR + Duration::from_secs(1);
        cache.used("kept cover", later);
        cache.insert("next".into(), blank(64), later);
        assert!(!cache.images.contains_key("cover"));
        assert!(cache.images.contains_key("kept cover"));
        assert!(cache.images.contains_key("row"), "small images stay");
        assert_eq!(cache.bytes, (512 * 512 + 48 * 48 + 64 * 64) * 4);
    }

    #[test]
    fn snaps_square_edges_to_three_tiers_and_shares_canonical_keys() {
        use crate::api::{CARD_TIER, PLAYER_TIER, SMALL_TIER};

        assert_eq!(SMALL_TIER, 128);
        assert_eq!(CARD_TIER, 384);
        assert_eq!(PLAYER_TIER, 800);

        let small_url = "https://lh3.googleusercontent.com/abc=w120-h120-l80-rj";
        let card_url = "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj";
        assert_eq!(
            key_for(small_url, ROW, ROW),
            key_for(card_url, PLAYER, PLAYER),
            "different FIFE suffixes collapse to the same 128 tier key"
        );
        assert_eq!(
            key_for(small_url, CARD, CARD),
            key_for(card_url, HEADER, HEADER),
            "cards and headers share the 384 tier key"
        );
        assert_eq!(
            request_url(small_url, COVER, COVER),
            "https://lh3.googleusercontent.com/abc=w800-h800-l80-rj"
        );
        assert_eq!(
            request_url(small_url, COVER, (COVER as f32 * 1.5).round() as u32),
            "https://lh3.googleusercontent.com/abc=w800-h800-l80-rj",
            "150% DPI cover stays capped at the 800 tier"
        );
    }

    #[test]
    fn reuses_larger_cached_tier_from_memory_and_disk() {
        use std::io::Cursor;

        let url = "https://lh3.googleusercontent.com/tier-reuse=w120-h120-l80-rj";
        let canon = crate::api::canonical_key(url);

        // In-memory reuse: an 800px cover serves 384px and 128px locally.
        let mut cache = Cache::default();
        let mut big = SharedPixelBuffer::new(800, 800);
        big.make_mut_slice()
            .fill(slint::Rgba8Pixel::new(220, 40, 40, 255));
        cache.insert(
            square_key(&canon, crate::api::PLAYER_TIER),
            Image::from_rgba8(big),
            Instant::now(),
        );
        let reused = cache
            .larger_cached(&canon, crate::api::SMALL_TIER)
            .expect("finds 800 tier for 128 ask");
        let rgba = reused.to_rgba8().unwrap();
        let (small, accent, backdrop) = downscale(&rgba, crate::api::SMALL_TIER, PLAYER).unwrap();
        assert_eq!((small.width(), small.height()), (128, 128));
        assert!(accent.is_some() && backdrop.is_some());
        assert!(
            cache
                .larger_cached(&canon, crate::api::PLAYER_TIER)
                .is_none(),
            "no tier above 800"
        );

        // Lazy colour derivation when ROW populated the tier before PLAYER.
        let key128 = square_key(&canon, crate::api::SMALL_TIER);
        cache.insert(key128.clone(), Image::from_rgba8(small), Instant::now());
        assert!(!cache.accents.contains_key(&key128));
        cache.ensure_look(&key128, PLAYER);
        assert!(cache.accents.contains_key(&key128));
        assert!(
            cache
                .backdrops
                .get(&key128)
                .and_then(|b| b.get(PLAYER))
                .is_some()
        );

        // On-disk reuse: 800px file serves a 128px request without touching network.
        let dir = std::env::temp_dir().join(format!("lily-tier-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            256,
            256,
            image::Rgb([20, 140, 220]),
        ))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
        let url_800 = crate::api::resize_thumb(url, crate::api::PLAYER_TIER);
        let url_128 = crate::api::resize_thumb(url, crate::api::SMALL_TIER);
        save(&dir, &url_800, &png.into_inner());
        let (buf, ..) = read_disk_tier(&dir, url, &url_128, ROW, crate::api::SMALL_TIER)
            .expect("decodes from the larger 800 tier on disk");
        assert_eq!((buf.width(), buf.height()), (128, 128));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quantises_banners_to_64px_steps_capped_at_2048() {
        assert_eq!(quantise_banner(1), 64);
        assert_eq!(quantise_banner(64), 64);
        assert_eq!(quantise_banner(65), 128);
        assert_eq!(quantise_banner(360), 384);
        assert_eq!(quantise_banner(2048), 2048);
        assert_eq!(quantise_banner(4000), 2048);

        assert_eq!(banner_size(BANNER), (1472, 384));
        assert_eq!(banner_size(BANNER * 2), (2048, 768));

        let url = "https://lh3.googleusercontent.com/artist=w2880-h1200-p-l90-rj";
        assert_eq!(
            request_url(url, BANNER, BANNER),
            "https://lh3.googleusercontent.com/artist=w1472-h384-p-l80-rj"
        );
        assert_eq!(
            request_url(url, BANNER, BANNER * 2),
            "https://lh3.googleusercontent.com/artist=w2048-h768-p-l80-rj"
        );
    }

    #[test]
    fn prefetch_skips_ram_disk_and_disallowed_hosts_with_bounded_lane() {
        use crate::api::{CARD_TIER, PLAYER_TIER, SMALL_TIER};

        assert_eq!(PREFETCH_SLOTS, 4);
        const { assert!(PREFETCH_SLOTS < PARALLEL_FETCHES) };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Disallowed host skips immediately without spawning.
        assert!(prefetch(rt.handle(), "https://example.com/art.jpg", CARD).is_none());

        // RAM hit (exact or larger tier) skips immediately without spawning.
        let url = "https://lh3.googleusercontent.com/prefetch-ram=w120-h120-l80-rj";
        let canon = crate::api::canonical_key(url);
        CACHE.with(|c| {
            c.borrow_mut()
                .insert(square_key(&canon, PLAYER_TIER), blank(16), Instant::now());
        });
        assert!(prefetch(rt.handle(), url, COVER).is_none());
        assert!(prefetch(rt.handle(), url, CARD).is_none());
        assert!(prefetch(rt.handle(), url, ROW).is_none());
        CACHE.with(|c| {
            c.borrow_mut()
                .images
                .remove(&square_key(&canon, PLAYER_TIER))
        });

        // At 300% DPI, logical CARD snaps to PLAYER_TIER just like `load()`.
        set_scale(3.0);
        let hi_url = "https://lh3.googleusercontent.com/prefetch-dpi=w120-h120-l80-rj";
        let hi_canon = crate::api::canonical_key(hi_url);
        assert_eq!(crate::api::snap_artwork_tier(physical(CARD)), PLAYER_TIER);
        CACHE.with(|c| {
            c.borrow_mut().insert(
                square_key(&hi_canon, PLAYER_TIER),
                blank(16),
                Instant::now(),
            );
        });
        assert!(prefetch(rt.handle(), hi_url, CARD).is_none());
        CACHE.with(|c| {
            c.borrow_mut()
                .images
                .remove(&square_key(&hi_canon, PLAYER_TIER))
        });
        set_scale(1.0);

        // Disk hit on exact or larger tier satisfies `disk_has_tier`.
        let dir = std::env::temp_dir().join(format!("lily-prefetch-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let disk_url = "https://lh3.googleusercontent.com/prefetch-disk=w120-h120-l80-rj";
        let url_small = crate::api::resize_thumb(disk_url, SMALL_TIER);
        let url_card = crate::api::resize_thumb(disk_url, CARD_TIER);
        let url_player = crate::api::resize_thumb(disk_url, PLAYER_TIER);
        assert!(!disk_has_tier(&dir, disk_url, &url_card, CARD_TIER));
        save(&dir, &url_card, &[1, 2, 3]);
        assert!(disk_has_tier(&dir, disk_url, &url_card, CARD_TIER));
        assert!(disk_has_tier(&dir, disk_url, &url_small, SMALL_TIER));
        assert!(!disk_has_tier(&dir, disk_url, &url_player, PLAYER_TIER));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
