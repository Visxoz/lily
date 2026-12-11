//! Destructive edits show at once and wait behind their toast's Undo; YouTube
//! hears of one only as the toast goes, another edit comes, or the app quits.

use std::{rc::Rc, time::Duration};

use tokio::task::{AbortHandle, JoinHandle};

use super::{
    App,
    library::playlist_edit::{Deleted, Removed},
    session::Removal,
};
use crate::{
    api::{self, Api, Rating, Route, Track},
    i18n::tr,
    queue::Taken,
};

/// How long quitting, signing in or out, or opening a page waits on YouTube.
const WAIT: Duration = Duration::from_secs(3);

/// An edit shown already, held while its toast offers Undo.
pub(super) enum Edit {
    History(Box<Removal>),
    Queue(Taken<Track>),
    Songs(Removed),
    /// `was`, the session's rating before, for putting back.
    Unlike {
        id: String,
        was: Option<Rating>,
    },
    Delete(Deleted),
}

/// What YouTube is told, owned so it can go to a worker.
#[derive(Debug, PartialEq)]
enum Request {
    History(String),
    Songs(String, Vec<Track>),
    Unlike(String),
    Delete(String),
}

impl Request {
    async fn send(self, api: Api) -> api::Result<()> {
        match self {
            Request::History(token) => api.remove_from_history(&token).await,
            Request::Songs(id, tracks) => api.remove_from_playlist(&id, &tracks).await,
            Request::Unlike(id) => api.rate(&id, Rating::None).await,
            Request::Delete(id) => api.delete_playlist(&id).await,
        }
    }
}

/// Waits, at most `WAIT`, for `sends` to finish; they carry on past it.
async fn finish(sends: Vec<AbortHandle>) {
    let finished = async {
        while sends.iter().any(|send| !send.is_finished()) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let _ = tokio::time::timeout(WAIT, finished).await;
}

impl Edit {
    /// None for an edit YouTube never needs to hear of.
    fn request(&self) -> Option<Request> {
        match self {
            Edit::History(removal) => removal.track.set_video_id.clone().map(Request::History),
            Edit::Queue(_) => None,
            // Cloned, as a refusal puts them back.
            Edit::Songs(removed) => Some(Request::Songs(
                removed.target.id.clone(),
                removed.taken.iter().map(|(_, t)| t.clone()).collect(),
            )),
            Edit::Unlike { id, .. } => Some(Request::Unlike(id.clone())),
            Edit::Delete(deleted) => Some(Request::Delete(deleted.id.clone())),
        }
    }

    /// Whether loading `route` from YouTube would bring back what it took.
    fn touches(&self, route: &Route) -> bool {
        match (self, route) {
            (Edit::History(_), Route::History) => true,
            (Edit::Songs(removed), Route::Playlist(id)) => *id == removed.target.id,
            (Edit::Unlike { .. }, Route::LibrarySongs) => true,
            (Edit::Unlike { .. }, Route::Playlist(id)) => id == "LM",
            (Edit::Delete(_), Route::Library | Route::LibraryPlaylists) => true,
            (Edit::Delete(deleted), Route::Playlist(id)) => *id == deleted.id,
            _ => false,
        }
    }
}

impl App {
    /// Toasts `message` with Undo, holding `edit` until the toast goes.
    pub(super) fn offer_undo(self: &Rc<Self>, message: String, edit: Edit) {
        // First, as it commits the edit before.
        self.toast_with(message, tr!("Undo"));
        *self.undo.borrow_mut() = Some(edit);
    }

    /// Takes the held edit should `held` pick it, leaving it unsent.
    pub(super) fn take_undo_if(&self, held: impl FnOnce(&Edit) -> bool) -> Option<Edit> {
        let mut undo = self.undo.borrow_mut();
        undo.take_if(|edit| held(edit))
    }

    pub(super) fn undo(self: &Rc<Self>) {
        let edit = self.undo.borrow_mut().take();
        if let Some(edit) = edit {
            self.put_back(edit);
        }
    }

    /// Back as it was, with no word to YouTube.
    fn put_back(self: &Rc<Self>, edit: Edit) {
        match edit {
            Edit::History(removal) => self.put_back_play(*removal),
            Edit::Queue(taken) => self.put_back_queue(taken),
            Edit::Songs(removed) => self.put_back_songs(&removed),
            Edit::Unlike { id, was } => self.put_back_like(&id, was),
            Edit::Delete(deleted) => self.put_back_playlist(deleted),
        }
    }

    /// Tells YouTube of the held edit.
    pub(super) fn commit_undo(self: &Rc<Self>) {
        let Some(edit) = self.undo.borrow_mut().take() else {
            return;
        };
        self.drop_toast_action();
        let Some(request) = edit.request() else {
            return self.edit_sent(edit);
        };
        let send = request.send(self.api.clone());
        let sending = self.spawn(send, move |app, result| match result {
            Ok(()) => app.edit_sent(edit),
            Err(e) => app.edit_refused(edit, &e),
        });
        let mut sends = self.undo_send.borrow_mut();
        sends.retain(|send| !send.is_finished());
        sends.push(sending);
    }

    /// Commits the held edit, then runs `then` once every edit on its way is
    /// answered or `WAIT` has passed.
    pub(super) fn commit_undo_then(self: &Rc<Self>, then: impl FnOnce(&Rc<Self>) + 'static) {
        self.commit_undo();
        let sends = self.undo_send.borrow().clone();
        if sends.iter().all(AbortHandle::is_finished) {
            return then(self);
        }
        self.spawn(finish(sends), move |app, ()| then(app));
    }

    /// Whether YouTube's copy of `route` would bring back what the held edit took.
    pub(super) fn undo_touches(&self, route: &Route) -> bool {
        (self.undo.borrow().as_ref()).is_some_and(|edit| edit.touches(route))
    }

    /// Commits first should the held edit touch `route`, so its page leaves it out.
    pub(super) fn commit_undo_for(
        self: &Rc<Self>,
        route: Route,
        then: impl FnOnce(&Rc<Self>, Route) + 'static,
    ) {
        if self.undo_touches(&route) {
            self.commit_undo_then(move |app| then(app, route));
        } else {
            then(self, route);
        }
    }

    /// Stops sends on their way, as the account changes and their retries would
    /// go with the next cookie; one still held goes with the account.
    pub(super) fn drop_undo(&self) {
        self.undo.borrow_mut().take();
        for sending in self.undo_send.take() {
            sending.abort();
        }
    }

    /// The held edit sent, and those on their way given up to `WAIT` before
    /// the runtime stops.
    pub(super) fn commit_undo_on_exit(&self) {
        let held = self.undo.borrow_mut().take();
        let request = held.as_ref().and_then(Edit::request);
        if let (Some(edit), None) = (&held, &request) {
            self.edit_settled(edit);
        }
        let task = request.map(|request| self.rt.spawn(request.send(self.api.clone())));
        let mut sends = self.undo_send.take();
        sends.extend(task.as_ref().map(JoinHandle::abort_handle));
        if sends.is_empty() {
            return;
        }
        self.rt.block_on(finish(sends));
        // Any cookie their answers renewed.
        self.api.save_session();
        let (Some(edit), Some(task)) = (held, task) else {
            return;
        };
        let sent = if task.is_finished() {
            (self.rt.block_on(task).map_err(|e| e.to_string())).and_then(|sent| sent)
        } else {
            Err("YouTube didn't answer".into())
        };
        match sent {
            Ok(()) => self.edit_settled(&edit),
            Err(e) => log::warn!("could not send an edit as the app quit: {e}"),
        }
    }

    fn edit_sent(self: &Rc<Self>, edit: Edit) {
        self.edit_settled(&edit);
        if let Edit::Delete(deleted) = &edit {
            self.playlist_gone(deleted);
        }
    }

    /// What follows once YouTube took the edit, or will never hear of it again.
    fn edit_settled(&self, edit: &Edit) {
        match edit {
            Edit::History(_) | Edit::Queue(_) => {}
            Edit::Songs(_) => self.forget_page(&Route::LibraryPlaylists),
            Edit::Unlike { .. } => self.ratings_changed(),
            Edit::Delete(deleted) => self.playlist_deleted(deleted),
        }
    }

    /// Refused: put back as Undo would, saying so unless a later edit is held,
    /// as a toast would commit it and lose its Undo.
    fn edit_refused(self: &Rc<Self>, edit: Edit, e: &str) {
        let message = match &edit {
            Edit::History(removal) => tr!(
                "Couldn't remove \u{201c}{}\u{201d} from your history: {}",
                removal.track.title,
                e
            ),
            Edit::Queue(_) => return,
            Edit::Songs(removed) => {
                if removed.dedup {
                    tr!("Couldn't remove the duplicates: {}", e)
                } else {
                    tr!("Couldn't remove the songs: {}", e)
                }
            }
            Edit::Unlike { .. } => tr!("Couldn't rate the song: {}", e),
            Edit::Delete(deleted) => {
                tr!("Couldn't delete \u{201c}{}\u{201d}: {}", deleted.title, e)
            }
        };
        let partly = match &edit {
            Edit::Songs(removed) => removed.partly_sent(),
            _ => None,
        };
        self.put_back(edit);
        if let Some(route) = partly {
            // Earlier batches may have gone through, so reload YouTube's copy.
            self.forget_page(&route);
            if self.state.borrow().route == route {
                self.reload();
            }
        }
        if self.undo.borrow().is_some() {
            log::warn!("{message}");
        } else {
            self.toast(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::Queue;

    #[test]
    fn asks_only_what_youtube_must_hear_and_guards_its_pages() {
        let unlike = Edit::Unlike {
            id: "v1".into(),
            was: None,
        };
        assert_eq!(unlike.request(), Some(Request::Unlike("v1".into())));
        assert!(unlike.touches(&Route::Playlist("LM".into())));
        assert!(unlike.touches(&Route::LibrarySongs));
        assert!(!unlike.touches(&Route::Playlist("PL1".into())));

        let mut queue = Queue::<Track>::new();
        queue.set(vec![Track::default(), Track::default()], 0, false);
        let cleared = Edit::Queue(queue.clear_upcoming().unwrap());
        assert_eq!(cleared.request(), None, "the queue is this PC's alone");
        assert!(!cleared.touches(&Route::History));
    }
}
