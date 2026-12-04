//! Album, playlist and artist pages as they last loaded whole, so the next
//! launch shows them at once while a fresh copy loads. They belong to the
//! account signed in when they were saved.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use super::{data_dir, partial, prune, read_json, touch, write_atomic};
use crate::api::{Header, Page, Route, Section};

/// Past this, those opened longest ago go: some 200 pages at their largest.
const BUDGET: u64 = 50_000_000;
/// Room for some 700 songs a page.
const LARGEST: usize = 256 * 1024;
/// Well past what fits `LARGEST`, so a longer list isn't even copied.
const MOST_SONGS: usize = 1000;

#[derive(Serialize, Deserialize)]
struct Kept {
    header: Option<Header>,
    sections: Vec<Section>,
}

impl From<Page> for Kept {
    fn from(page: Page) -> Self {
        let mut header = page.header;
        unkept(&mut header);
        Self {
            header,
            sections: page.sections,
        }
    }
}

/// Not editable, as its entry IDs aren't saved, nor offered to the library,
/// as it is the account's own; the fresh copy brings both back.
fn unkept(header: &mut Option<Header>) {
    if let Some(h) = header.as_mut().filter(|h| h.editable) {
        h.editable = false;
        h.saved = None;
        h.save_id = None;
    }
}

/// Whether two copies of a page differ only in what isn't kept, so a fresh
/// one shows just as the disk's did.
pub fn kept_alike(a: (&Option<Header>, &[Section]), b: (&Option<Header>, &[Section])) -> bool {
    let kept = |(header, sections): (&Option<Header>, &[Section])| {
        let mut header = header.clone();
        unkept(&mut header);
        let mut sections = sections.to_vec();
        for section in &mut sections {
            if let Section::Tracks { tracks, .. } = section {
                tracks.iter_mut().for_each(|t| t.set_video_id = None);
            }
        }
        (header, sections)
    };
    kept(a) == kept(b)
}

/// Saves are numbered on the UI thread, so a late one never undoes a newer
/// one nor lands after the pages were dropped.
struct Order {
    dropped: u64,
    done: HashMap<String, u64>,
}

static NEXT: AtomicU64 = AtomicU64::new(0);
/// Held only for a moment, as the UI thread takes it.
static ASKED: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);
/// Held through each save, so they reach the disk one at a time. Taken
/// before `ASKED` wherever both are.
static ORDER: LazyLock<Mutex<Order>> = LazyLock::new(|| {
    Mutex::new(Order {
        dropped: 0,
        done: HashMap::new(),
    })
});

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn pages_dir() -> PathBuf {
    data_dir().join("pages")
}

/// Beside the folder while it holds pages of an account since left, as
/// deleting them failed.
fn stale_mark(dir: &Path) -> PathBuf {
    dir.with_extension("stale")
}

/// Not a save's temporary file.
fn is_page(path: &Path) -> bool {
    path.extension().is_some_and(|x| x == "json")
}

/// Other pages aren't kept.
fn key(route: &Route) -> Option<(&str, &str)> {
    match route {
        // Uploads can be deleted from elsewhere, so they never outlive the run.
        route if route.is_upload() => None,
        Route::Album(id) => Some(("album", id)),
        Route::Playlist(id) => Some(("playlist", id)),
        Route::Artist(id) => Some(("artist", id)),
        Route::Podcast(id) => Some(("podcast", id)),
        _ => None,
    }
}

/// By a hash, as Windows ignores the case YouTube's IDs keep.
fn file_name(route: &Route) -> Option<String> {
    let (kind, id) = key(route)?;
    Some(format!("{:x}.json", Sha1::digest(format!("{kind} {id}"))))
}

pub fn keeps_page(route: &Route) -> bool {
    key(route).is_some()
}

/// Whether `page` would be saved, asked before copying it.
pub fn worth_saving(page: &Page) -> bool {
    page.more.is_none() && page.header_tracks().len() <= MOST_SONGS
}

/// Numbers a save of `route`'s page, in the order asked.
pub fn page_ticket(route: &Route) -> u64 {
    let ticket = NEXT.fetch_add(1, Ordering::Relaxed) + 1;
    if let Some(name) = file_name(route) {
        lock(&ASKED).insert(name, ticket);
    }
    ticket
}

/// Marks it as opened, for the order pages go in.
pub fn load_page(route: &Route) -> Option<Page> {
    load_in(&pages_dir(), route)
}

/// Saves `page`, which `worth_saving` passed, or without one removes the
/// saved copy.
pub fn save_page(route: &Route, page: Option<Page>, ticket: u64) {
    save_in(&pages_dir(), route, page, ticket);
}

/// Every page saved so far, which is the last account's.
pub(super) fn remove_pages() {
    remove_in(&pages_dir());
}

/// At startup, off the UI thread: what a run cut short leaves.
pub fn sweep_pages() {
    sweep_in(&pages_dir());
}

fn load_in(dir: &Path, route: &Route) -> Option<Page> {
    let name = file_name(route)?;
    if stale_mark(dir).exists() {
        return None;
    }
    let order = lock(&ORDER);
    let pending = lock(&ASKED).get(&name) > order.done.get(&name);
    drop(order);
    if pending {
        return None;
    }
    let path = dir.join(name);
    let kept: Kept = read_json(&path)?;
    touch(&path);
    Some(Page {
        header: kept.header,
        sections: kept.sections,
        ..Default::default()
    })
}

fn save_in(dir: &Path, route: &Route, page: Option<Page>, ticket: u64) {
    let Some(name) = file_name(route) else {
        return;
    };
    let json = page
        .and_then(|page| serde_json::to_vec(&Kept::from(page)).ok())
        .filter(|json| json.len() <= LARGEST);
    let mut order = lock(&ORDER);
    // A newer one is on its way.
    let superseded = lock(&ASKED).get(&name).is_some_and(|&asked| asked > ticket);
    if ticket <= order.dropped || superseded {
        return;
    }
    let path = dir.join(&name);
    order.done.insert(name, ticket);
    let Some(json) = json else {
        let _ = fs::remove_file(&path);
        return;
    };
    // Unchanged, as a refresh mostly finds it, the copy stands.
    let added = match fs::read(&path) {
        Ok(saved) if saved == json => return,
        Ok(_) => false,
        Err(_) => true,
    };
    if let Err(e) = fs::create_dir_all(dir).and_then(|()| write_atomic(&path, &json)) {
        log::warn!("could not save a page: {e}");
        // An older copy would show what the user since changed.
        let _ = fs::remove_file(&path);
    } else if added {
        prune(dir, BUDGET, None, |p| fs::remove_file(p).is_ok(), is_page);
    }
}

/// Deleted off the UI thread, renamed aside first, else marked stale so
/// none loads until they are gone.
fn remove_in(dir: &Path) {
    let mut order = lock(&ORDER);
    order.dropped = NEXT.load(Ordering::Relaxed);
    order.done.clear();
    lock(&ASKED).clear();
    let old = partial(dir, "old");
    if fs::rename(dir, &old).is_ok() {
        // Any stale pages went with it.
        let _ = fs::remove_file(stale_mark(dir));
        std::thread::spawn(move || fs::remove_dir_all(old));
    } else if dir.exists() {
        // Refused while a file in it is open.
        if let Err(e) = fs::write(stale_mark(dir), []) {
            log::warn!("could not mark the last account's pages: {e}");
        }
        let dir = dir.to_owned();
        std::thread::spawn(move || remove_stale(&dir));
    }
}

/// Deletes pages marked stale, and then the mark. Unlocked, so no save or
/// load waits on it; a save landing meanwhile leaves the mark for the sweep.
fn remove_stale(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Err(e) if dir.exists() => log::warn!("could not remove the last account's pages: {e}"),
        _ => {
            let _ = fs::remove_file(stale_mark(dir));
        }
    }
}

fn sweep_in(dir: &Path) {
    if stale_mark(dir).exists() {
        remove_stale(dir);
    }
    if let Ok(entries) = fs::read_dir(dir) {
        // Under the lock, so no save's own temporary file goes.
        let _order = lock(&ORDER);
        for path in entries.filter_map(|e| Some(e.ok()?.path())) {
            if path.extension().is_some_and(|x| x == "tmp") {
                let _ = fs::remove_file(path);
            }
        }
    }
    // Folders `remove_in` renamed, should the app have closed before they went.
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return;
    };
    let prefix = format!("{}.", name.to_string_lossy());
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let found = entry.file_name();
        let found = found.to_string_lossy();
        if found.starts_with(&prefix) && found.ends_with(".old") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::api::{QueueMode, Track};

    fn page(title: &str, songs: usize) -> Page {
        let track = Track {
            id: "abcdefghijk".into(),
            set_video_id: Some("entry".into()),
            ..Default::default()
        };
        Page {
            header: Some(Header {
                title: title.into(),
                editable: true,
                saved: Some(false),
                ..Default::default()
            }),
            sections: vec![Section::Tracks {
                title: String::new(),
                tracks: vec![track; songs],
                mode: QueueMode::Section,
                numbered: false,
            }],
            ..Default::default()
        }
    }

    fn save(dir: &Path, route: &Route, page: Page) {
        save_in(
            dir,
            route,
            Some(page).filter(worth_saving),
            page_ticket(route),
        );
    }

    fn title(dir: &Path, route: &Route) -> Option<String> {
        Some(load_in(dir, route)?.header?.title)
    }

    #[test]
    fn an_own_playlist_read_back_is_alike_its_fresh_copy() {
        let alike =
            |a: &Page, b: &Page| kept_alike((&a.header, &a.sections), (&b.header, &b.sections));
        let fresh = page("Mine", 2);
        let json = serde_json::to_string(&Kept::from(fresh.clone())).unwrap();
        let kept: Kept = serde_json::from_str(&json).unwrap();
        let read = Page {
            header: kept.header,
            sections: kept.sections,
            ..Default::default()
        };
        assert_ne!(read.header, fresh.header);
        assert!(alike(&read, &fresh), "differs only in what isn't kept");
        assert!(!alike(&read, &page("Renamed", 2)));
        assert!(!alike(&read, &page("Mine", 3)));

        // Only an own playlist's library flags go unkept.
        let mut theirs = page("Theirs", 2);
        theirs.header.as_mut().unwrap().editable = false;
        let mut saved = theirs.clone();
        saved.header.as_mut().unwrap().saved = Some(true);
        assert!(!alike(&theirs, &saved));
    }

    // One test, as dropping the pages voids every ticket taken before.
    #[test]
    fn keeps_whole_pages_in_order_and_within_bounds() {
        let dir = std::env::temp_dir().join(format!("lily-pages-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (mine, theirs) = (Route::Playlist("PLa".into()), Route::Playlist("PLA".into()));

        save(&dir, &mine, page("Mine", 1));
        let saved = load_in(&dir, &mine).unwrap();
        let header = saved.header.as_ref().unwrap();
        assert_eq!(header.title, "Mine");
        assert!(!header.editable, "its entry IDs aren't saved");
        assert_eq!(
            header.saved, None,
            "nor offered to the library, as it is own"
        );
        assert_eq!(saved.header_tracks()[0].set_video_id, None);
        assert_eq!(title(&dir, &theirs), None, "differing in case");
        assert!(!keeps_page(&Route::Library));

        let (older, newer) = (page_ticket(&mine), page_ticket(&mine));
        assert_eq!(title(&dir, &mine), None, "a save on its way");
        save_in(&dir, &mine, Some(page("Newer", 1)), newer);
        save_in(&dir, &mine, Some(page("Older", 1)), older);
        assert_eq!(title(&dir, &mine).as_deref(), Some("Newer"));
        let mut partial = page("Partial", 1);
        partial.more = Some(crate::api::More::Search(String::new()));
        save(&dir, &mine, partial);
        assert_eq!(title(&dir, &mine), None, "a partial copy removes it");
        save(&dir, &mine, page("Long", 2000));
        assert_eq!(title(&dir, &mine), None, "too long to keep");

        let ticket = page_ticket(&mine);
        fs::write(stale_mark(&dir), []).unwrap();
        remove_in(&dir);
        assert!(!stale_mark(&dir).exists(), "gone with the pages it marked");
        save_in(&dir, &mine, Some(page("Late", 1)), ticket);
        assert!(!dir.exists(), "asked before the pages were dropped");
        save(&dir, &mine, page("Next", 1));
        assert!(title(&dir, &mine).is_some());

        let set = |route: &Route, secs| {
            let path = dir.join(file_name(route).unwrap());
            let file = fs::File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        save(&dir, &theirs, page("Theirs", 1));
        set(&mine, 1);
        set(&theirs, 2);
        let one = fs::metadata(dir.join(file_name(&theirs).unwrap()))
            .unwrap()
            .len();
        prune(&dir, one, None, |p| fs::remove_file(p).is_ok(), is_page);
        assert_eq!(title(&dir, &mine), None, "opened longest ago");
        assert!(title(&dir, &theirs).is_some());

        fs::write(stale_mark(&dir), []).unwrap();
        assert_eq!(title(&dir, &theirs), None, "the last account's");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(stale_mark(&dir));
    }

    #[test]
    fn sweeps_what_a_run_cut_short() {
        let root = std::env::temp_dir().join(format!("lily-sweep-{}", std::process::id()));
        let dir = root.join("pages");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("pages.3.old")).unwrap();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.json"), "{}").unwrap();
        fs::write(dir.join("a.1.tmp"), "").unwrap();
        fs::write(root.join("keep.old"), "").unwrap();

        sweep_in(&dir);
        assert!(dir.join("a.json").exists());
        assert!(!dir.join("a.1.tmp").exists());
        assert!(!root.join("pages.3.old").exists());
        assert!(root.join("keep.old").exists(), "not a folder of pages");

        fs::write(stale_mark(&dir), []).unwrap();
        sweep_in(&dir);
        assert!(
            !dir.exists() && !stale_mark(&dir).exists(),
            "the last account's"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
