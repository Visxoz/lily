//! Listening along as a guest: the host's songs play here from this PC's own streams,
//! at the second the host is on.

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};

use slint::Image;

use super::{Lookup, Role, Session};
use crate::{
    QueueItem,
    api::{self, Rating, Track},
    app::{
        App, State, account::scrobble::HeldPlay, playback::stash::SavedPlayback, s,
        session::Listening,
    },
    i18n::tr,
    images,
    jam::{self, Action, Bucket, Entry, Message, Minute, QUEUE_LIMIT, ticks},
    queue::Queue,
};

/// How often the position is checked against the host's.
const CHECK_EVERY: Duration = Duration::from_secs(10);
/// Further off than this many seconds, it jumps to the host's, though not often.
const DRIFT: f64 = 0.3;
const SEEK_EVERY: Duration = Duration::from_secs(5);
const RESUME_EVERY: Duration = Duration::from_secs(2);
/// Settles the rows a scroll goes past, whose covers are asked for together.
const ARTWORK_SETTLE: Duration = Duration::from_millis(150);

pub(super) struct Guest {
    /// The user's own queue and place, put back on leaving.
    pub(super) saved: SavedPlayback,
    listening: Listening,
    scrobble: HeldPlay,
    pub(super) slot: Option<u8>,
    /// The shared queue from the host's song on, by its revision.
    revision: Option<u32>,
    pub(super) queue: Vec<Entry>,
    /// Counts changes to what Up next shows of it.
    edits: u64,
    /// The host's song, which requests name.
    pub(super) entry_id: Option<u32>,
    /// The entry and song this PC follows, until it has to start over.
    following: Option<(u32, String)>,
    pub(super) state: Option<jam::State>,
    /// A state whose queue hasn't come yet.
    waiting: Option<jam::State>,
    /// The state is a guess, the song having ended here before the host said so.
    predicted: bool,
    ended: bool,
    /// The host's song can't play here.
    pub(super) sitting_out: bool,
    /// YouTube's own details for songs in the shared queue.
    tracks: HashMap<String, Track>,
    last_check: Instant,
    last_correction: Option<Instant>,
    last_resume: Option<Instant>,
    starts: Starts,
    resync: Bucket,
    notices: Bucket,
    artwork: Minute,
    lookup: Option<Lookup>,
    ahead: Option<Ahead>,
    /// One look-up ahead a song, however often the host changes what's next.
    looked_ahead: bool,
}

/// The next song, looked up as this one plays.
struct Ahead {
    id: String,
    lookup: Option<Lookup>,
    found: Option<Track>,
    /// The host is on it already, so it starts once found.
    wanted: bool,
}

/// How often songs may start, so a busy host can't have this PC ask YouTube without end.
struct Starts {
    minute: Minute,
    next: i64,
}

impl Starts {
    fn new() -> Self {
        Self {
            minute: Minute::new(20),
            next: 0,
        }
    }

    /// Milliseconds until the next may start; 0 takes its place now.
    fn wait(&mut self, now: i64) -> i64 {
        let due = self.next.max(self.minute.next_ms());
        if now >= 0 && now >= due && self.minute.accept(now) {
            self.started(now);
            return 0;
        }
        due - now.max(0)
    }

    /// Counts a slow look-up's song from when it started.
    fn started(&mut self, now: i64) {
        self.minute.postpone_latest(now);
        self.next = now.saturating_add(1_000);
    }
}

impl Guest {
    fn new(saved: SavedPlayback, listening: Listening, scrobble: HeldPlay) -> Self {
        Self {
            saved,
            listening,
            scrobble,
            slot: None,
            revision: None,
            queue: Vec::new(),
            edits: 0,
            entry_id: None,
            following: None,
            state: None,
            waiting: None,
            predicted: false,
            ended: false,
            sitting_out: false,
            tracks: HashMap::new(),
            last_check: Instant::now(),
            last_correction: None,
            last_resume: None,
            starts: Starts::new(),
            resync: Bucket::new(1, 5_000),
            notices: Bucket::new(1, 2_000),
            artwork: Minute::new(2 * QUEUE_LIMIT),
            lookup: None,
            ahead: None,
            looked_ahead: false,
        }
    }

    pub(super) fn host_plays(&self) -> bool {
        self.state.is_some_and(|state| state.playing)
    }

    /// The entry the host is on.
    fn entry(&self) -> Option<&Entry> {
        let id = self.entry_id?;
        self.queue.iter().find(|entry| entry.entry_id == id)
    }

    /// The entry after the one followed, while the queue is up to date.
    fn next_entry(&self) -> Option<&Entry> {
        let current = self
            .state
            .is_some_and(|s| Some(s.queue_rev) == self.revision);
        let (id, _) = self.following.as_ref()?;
        let at = self.queue.iter().position(|entry| entry.entry_id == *id)?;
        (self.queue.get(at + 1)).filter(|_| current && self.waiting.is_none())
    }

    fn looks_up(&self, id: &str) -> bool {
        let ahead = self.ahead.as_ref().filter(|ahead| ahead.id == id);
        ahead.is_some_and(|ahead| ahead.lookup.is_some())
            || self.lookup.is_some() && self.following.as_ref().is_some_and(|(_, on)| on == id)
    }

    /// Whether the song followed is on its way.
    fn is_looking(&self) -> bool {
        let wanted = |ahead: &Ahead| ahead.wanted && ahead.lookup.is_some();
        self.lookup.is_some() || self.ahead.as_ref().is_some_and(wanted)
    }

    fn keep_track(&mut self, track: Track) {
        let known = self.tracks.get(&track.id).map(|known| &known.thumb);
        if known != Some(&track.thumb) {
            self.edits += 1;
        }
        self.tracks.insert(track.id.clone(), track);
    }

    fn forget_place(&mut self) {
        self.state = None;
        self.waiting = None;
        self.lookup = None;
    }
}

impl State {
    /// Up next's rows as a guest: how many, which plays, and a number that changes with them.
    pub(in crate::app) fn jam_rows(&self) -> Option<(usize, Option<usize>, u64)> {
        let guest = self.jam_guest()?;
        let current = guest.entry_id;
        let at = (guest.queue.iter()).position(|entry| Some(entry.entry_id) == current);
        Some((guest.queue.len(), at, guest.edits))
    }

    pub(in crate::app) fn jam_row_thumb(&self, row: usize) -> Option<&String> {
        let guest = self.jam_guest()?;
        let track = guest.tracks.get(&guest.queue.get(row)?.video_id)?;
        track.thumb.as_ref()
    }

    /// A row of the shared queue, for a guest.
    pub(in crate::app) fn jam_row(
        &self,
        row: usize,
        selected: bool,
        art: Option<Image>,
    ) -> Option<QueueItem> {
        let guest = self.jam_guest()?;
        let entry = guest.queue.get(row)?;
        let track = guest.tracks.get(&entry.video_id);
        let duration = Some(entry.duration_s).filter(|&secs| secs > 0);
        Some(QueueItem {
            id: s(&entry.video_id),
            title: s(entry_title(entry)),
            artists: s(&entry.artist),
            duration: s(duration.map(api::format_duration).unwrap_or_default()),
            art: art.unwrap_or_default(),
            current: guest.entry_id == Some(entry.entry_id),
            recommended: false,
            selected,
            local: false,
            rating: track.map_or(Rating::None, |t| t.rating).index(),
            added_by: s(self.jam_name(entry.added_by)),
            added_slot: entry.added_by.into(),
        })
    }

    /// The guest who is, or was until they lost their connection, in `slot`. The host's
    /// own songs name no one.
    fn jam_name(&self, slot: u8) -> &str {
        let jam = self.jam.as_ref().filter(|_| slot != 0);
        jam.map_or("", |jam| jam.name_of(slot))
    }

    /// Who added the user's own row `row` in this Jam, with their slot.
    pub(in crate::app) fn jam_credit(&self, row: usize) -> (&str, u8) {
        let slot = (self.jam_host()).map_or(0, |host| host.room.credit(self.queue.origin(row)));
        (self.jam_name(slot), slot)
    }

    /// The songs a guest sees in Up next, by ID, leaving out those YouTube doesn't have.
    pub(in crate::app) fn jam_song_ids(&self) -> Option<Vec<String>> {
        let ids = self.jam_guest()?.queue.iter().map(|entry| &entry.video_id);
        Some(ids.filter(|id| !id.is_empty()).cloned().collect())
    }

    /// Whether a guest's host is there to be followed.
    pub(in crate::app) fn follows_jam_host(&self) -> bool {
        self.is_jam_guest() && self.jam.as_ref().is_some_and(Session::connected)
    }

    fn is_loading_jam_song(&self) -> bool {
        let Some(jam) = self.jam.as_ref().filter(|jam| jam.connected()) else {
            return false;
        };
        jam.guest().is_some_and(|guest| {
            self.queue.is_empty()
                && !jam.paused_here
                && !guest.sitting_out
                && guest.entry().is_some()
        })
    }
}

fn entry_title(entry: &Entry) -> &str {
    if entry.title.is_empty() {
        tr!("Not available")
    } else {
        &entry.title
    }
}

/// What a new state from the host takes.
enum Follow {
    Start,
    /// The song goes on, with what's next maybe another.
    Align {
        new_window: bool,
    },
    Switch {
        to: (u32, String),
        keep_ahead: bool,
        cut_short: bool,
    },
}

/// Where the song followed is to come from.
enum Source {
    Found(Track),
    /// With what's known of it already.
    LookUp(Option<Track>),
}

impl App {
    /// Only once the host was heard from, so a relay alone can't stop the user's music.
    pub(super) fn begin_jam_guest(self: &Rc<Self>) {
        let saved = self.set_aside_playback(Queue::new());
        {
            let mut guard = self.state.borrow_mut();
            let state = &mut *guard;
            let listening = std::mem::take(&mut state.playback.listening);
            let scrobble = state.scrobbler.set_aside_play();
            if let Some(jam) = &mut state.jam {
                let guest = Guest::new(saved, listening, scrobble);
                jam.role = Role::Guest(Box::new(guest));
            }
        }
        self.pause_now_playing_scrobble();
        self.apply_skip_silence();
        self.clear_jam_song();
        self.show_jam();
    }

    /// Puts the user's own queue and place back, paused.
    pub(super) fn finish_jam_guest(self: &Rc<Self>, guest: Guest) {
        self.restore_playback(guest.saved, false);
        let state = &mut *self.state.borrow_mut();
        state.playback.listening = guest.listening;
        let generation = state.playback.generation;
        state.scrobbler.restore_play(guest.scrobble, generation);
    }

    /// Lets a song that sounds play on; nothing else starts until the host is heard again.
    pub(super) fn wait_for_jam_host(self: &Rc<Self>) {
        self.cancel_jam_ahead();
        self.jam_work.start.stop();
        self.jam_work.align.stop();
        let unheard = {
            let state = &mut *self.state.borrow_mut();
            let Some(guest) = state.jam_guest_mut() else {
                return;
            };
            guest.forget_place();
            guest.revision = None;
            state.queue.current().is_some() && !state.playback.started
        };
        if unheard {
            self.clear_jam_song();
        } else {
            self.show_jam_entry();
        }
    }

    pub(super) fn receive_jam_guest(self: &Rc<Self>, message: Message) {
        let connected = (self.state.borrow().jam.as_ref()).is_some_and(Session::connected);
        if !connected {
            return;
        }
        match message {
            Message::Roster {
                members,
                permissions,
                recipient,
            } => {
                if let Some(jam) = &mut self.state.borrow_mut().jam {
                    jam.members = members;
                    jam.permissions = permissions;
                    if let Some(guest) = jam.guest_mut() {
                        guest.slot = Some(recipient);
                    }
                }
                self.show_jam_people();
                self.show_jam();
            }
            Message::Queue { rev, entries } => self.receive_jam_queue(rev, entries),
            Message::State(state) => self.follow_jam(state, false),
            Message::Refused(_) => {
                let tell = (self.state.borrow_mut().jam_guest_mut())
                    .is_some_and(|guest| guest.notices.take(ticks()));
                if tell {
                    self.toast(tr!("The host declined this request"));
                }
            }
            // A guest is never asked anything.
            Message::Knock { .. } | Message::Request { .. } => {}
        }
    }

    fn receive_jam_queue(self: &Rc<Self>, rev: u32, entries: Vec<Entry>) {
        let (empty, waiting) = {
            let mut state = self.state.borrow_mut();
            let Some(guest) = state.jam_guest_mut() else {
                return;
            };
            guest.revision = Some(rev);
            if guest.queue != entries {
                let ids: HashSet<&str> = entries.iter().map(|e| e.video_id.as_str()).collect();
                guest.tracks.retain(|id, _| ids.contains(id.as_str()));
                guest.queue = entries;
                guest.edits += 1;
            }
            let waiting = guest.waiting.filter(|state| state.queue_rev == rev);
            (guest.queue.is_empty(), waiting)
        };
        self.refresh_queue();
        if empty {
            self.cancel_jam_ahead();
            self.jam_work.start.stop();
            self.jam_work.align.stop();
            if let Some(guest) = self.state.borrow_mut().jam_guest_mut() {
                guest.forget_place();
                guest.following = None;
                guest.entry_id = None;
                guest.sitting_out = false;
            }
            self.clear_jam_song();
            self.show_jam();
        } else if let Some(state) = waiting {
            self.follow_jam(state, false);
        }
    }

    /// Moves to the song and second in `to`; `predicted` as this PC works out the
    /// host's next song itself.
    fn follow_jam(self: &Rc<Self>, to: jam::State, predicted: bool) {
        let follow = {
            let mut guard = self.state.borrow_mut();
            let State { jam, queue, .. } = &mut *guard;
            let Some(jam) = jam else { return };
            let Some(now) = jam.link.relay_now_ms() else {
                return;
            };
            let Role::Guest(guest) = &mut jam.role else {
                return;
            };
            // A time that can't be right moves nothing.
            if to.target(now, 0.0).is_none() {
                return;
            }
            let current = guest.revision == Some(to.queue_rev);
            if current && guest.queue.is_empty() {
                return;
            }
            let mut entries = guest.queue.iter().filter(|_| current);
            let entry = entries.find(|entry| entry.entry_id == to.entry_id);
            let Some(entry) = entry.map(|entry| (entry.entry_id, entry.video_id.clone())) else {
                guest.waiting = Some(to);
                if guest.resync.take(ticks()) {
                    let ask = Message::Request {
                        entry_id: to.entry_id,
                        action: Action::Resync,
                    };
                    jam.send(ask, None);
                }
                return;
            };
            let new_window = guest
                .state
                .is_none_or(|state| state.queue_rev != to.queue_rev);
            guest.waiting = None;
            guest.state = Some(to);
            // Nor was a song this PC only guessed at one the host cut short.
            let guessed = std::mem::replace(&mut guest.predicted, predicted);
            if guest.following.as_ref() != Some(&entry) || guest.ended {
                let keep_ahead = guest.ahead.as_ref().is_some_and(|a| a.id == entry.1);
                Follow::Switch {
                    to: entry,
                    keep_ahead,
                    cut_short: !predicted && !guessed,
                }
            } else if queue.is_empty() {
                Follow::Start
            } else {
                Follow::Align { new_window }
            }
        };
        match follow {
            Follow::Start => self.start_jam_song(),
            Follow::Align { new_window } => {
                self.align_jam();
                if new_window {
                    self.prefetch_next();
                }
            }
            Follow::Switch {
                to,
                keep_ahead,
                cut_short,
            } => self.switch_jam_song(to, keep_ahead, cut_short),
        }
    }

    /// A song that played through is counted for the sleep timer as it ends, so only one
    /// the host `cut_short` is here.
    fn switch_jam_song(self: &Rc<Self>, to: (u32, String), keep_ahead: bool, cut_short: bool) {
        let heard = {
            let state = self.state.borrow();
            let paused_here = state.jam.as_ref().is_some_and(|jam| jam.paused_here);
            cut_short && state.playback.started && !paused_here
        };
        if heard {
            self.sleep_at_end();
        }
        if !keep_ahead {
            self.cancel_jam_ahead();
        }
        self.jam_work.start.stop();
        self.jam_work.align.stop();
        let playable = !to.1.is_empty();
        if let Some(guest) = self.state.borrow_mut().jam_guest_mut() {
            guest.lookup = None;
            if let Some(ahead) = &mut guest.ahead {
                ahead.wanted = false;
            }
            guest.entry_id = Some(to.0);
            guest.following = Some(to);
            guest.ended = false;
            guest.looked_ahead = false;
            guest.last_check = Instant::now();
            guest.last_correction = None;
            guest.sitting_out = false;
        }
        self.clear_jam_song();
        self.show_jam();
        if playable {
            self.start_jam_song();
        } else {
            self.sit_out_jam_song();
        }
        if heard {
            self.sleep_song_finished();
        }
    }

    /// Starts the song followed, once looked up and the limit on starts allows.
    pub(super) fn start_jam_song(self: &Rc<Self>) {
        let step = {
            let mut guard = self.state.borrow_mut();
            let State { jam, settings, .. } = &mut *guard;
            let Some(jam) = (jam.as_mut()).filter(|jam| jam.connected() && !jam.paused_here) else {
                return;
            };
            let Some(guest) = jam.guest_mut() else { return };
            let ready = guest.state.is_some()
                && guest.waiting.is_none()
                && !guest.ended
                && !guest.sitting_out
                && !guest.is_looking()
                && !self.jam_work.start.running();
            let song = guest
                .following
                .as_ref()
                .filter(|(_, id)| ready && !id.is_empty());
            let Some((_, id)) = song.cloned() else {
                return;
            };
            let wait = guest.starts.wait(ticks());
            if wait > 0 {
                Err(Duration::from_millis(wait.unsigned_abs()))
            } else {
                let known = guest.tracks.get(&id).cloned();
                let source = match guest.ahead.as_mut().filter(|ahead| ahead.id == id) {
                    Some(ahead) if ahead.lookup.is_some() => {
                        ahead.wanted = true;
                        return;
                    }
                    // One that failed may only have met a passing blip.
                    Some(ahead) => match ahead.found.take() {
                        Some(track) => Source::Found(track),
                        None => Source::LookUp(known),
                    },
                    None => match known {
                        // Whether it's AI isn't among what's known.
                        Some(track) if !settings.block_ai => Source::Found(track),
                        known => Source::LookUp(known),
                    },
                };
                Ok((id, source))
            }
        };
        match step {
            Err(wait) => self.after(&self.jam_work.start, wait, |app| app.start_jam_song()),
            Ok((id, Source::Found(track))) => self.finish_jam_lookup(&id, Some(track)),
            Ok((id, Source::LookUp(known))) => self.look_up_jam_song(id, known),
        }
    }

    fn look_up_jam_song(self: &Rc<Self>, id: String, known: Option<Track>) {
        let ticket = self.jam_work.ticket();
        let asked = id.clone();
        let task = self.look_up_jam_track(id, known, move |app, found| {
            let landed = (app.state.borrow_mut().jam_guest_mut())
                .and_then(|guest| guest.lookup.take_if(|lookup| lookup.ticket == ticket))
                .is_some();
            if landed {
                app.finish_jam_lookup(&asked, found);
            }
        });
        let lookup = Lookup { ticket, task };
        if let Some(guest) = self.state.borrow_mut().jam_guest_mut() {
            guest.lookup = Some(lookup);
        }
    }

    /// Only what YouTube itself says of a song reaches the player, history and scrobbles.
    fn finish_jam_lookup(self: &Rc<Self>, id: &str, found: Option<Track>) {
        let found = found.filter(|track| !self.state.borrow().leaves_out(track));
        let playable = found.is_some();
        {
            let mut guard = self.state.borrow_mut();
            let State {
                jam,
                queue,
                playback,
                ..
            } = &mut *guard;
            let Some(jam) = jam else { return };
            let now = jam.link.relay_now_ms();
            let may_start = jam.connected() && !jam.paused_here;
            let Some(guest) = jam.guest_mut() else { return };
            guest.ahead = None;
            let wanted = guest.following.as_ref().is_some_and(|(entry_id, on)| {
                let here = |e: &Entry| e.entry_id == *entry_id && e.video_id == *on;
                on == id && guest.queue.iter().any(here)
            });
            if !wanted {
                return;
            }
            if let Some(track) = found {
                guest.keep_track(track.clone());
                let target = now
                    .filter(|_| may_start && guest.waiting.is_none())
                    .and_then(|now| guest.state?.target(now, track.seconds()));
                let Some(target) = target else { return };
                guest.starts.started(ticks());
                queue.set(vec![track], 0, false);
                playback.resume = Some((id.to_owned(), target));
            }
        }
        if playable {
            self.start_current();
        } else {
            self.sit_out_jam_song();
        }
    }

    /// Drops the song looked up ahead, its stream and its place behind the current one.
    pub(in crate::app) fn cancel_jam_ahead(&self) {
        let dropped = (self.state.borrow_mut().jam_guest_mut())
            .is_some_and(|guest| guest.ahead.take().is_some());
        if dropped {
            self.cancel_prefetches(None);
            self.state.borrow_mut().queue.clear_upcoming();
        }
    }

    /// `cancel_jam_ahead`, unless the host is on that song by now.
    pub(in crate::app) fn stop_jam_ahead(&self) {
        let waits = (self.state.borrow().jam_guest()).is_some_and(Guest::is_looking);
        if !waits {
            self.cancel_jam_ahead();
        }
    }

    /// Looks up the host's next song and queues it here. Returns whether it's there,
    /// for its stream to be fetched.
    pub(in crate::app) fn prepare_jam_next(self: &Rc<Self>) -> bool {
        let next = {
            let state = self.state.borrow();
            let Some(guest) = state.jam_guest().filter(|_| state.playback.started) else {
                return false;
            };
            guest.next_entry().map(|entry| entry.video_id.clone())
        };
        let stale = {
            let state = self.state.borrow();
            let ahead = state.jam_guest().and_then(|guest| guest.ahead.as_ref());
            ahead.is_some_and(|ahead| Some(&ahead.id) != next.as_ref())
        };
        if stale {
            self.cancel_jam_ahead();
        }
        let Some(id) = next.filter(|id| !id.is_empty()) else {
            return false;
        };
        if self.is_paused() || self.skips_prefetch() {
            return false;
        }
        let known = {
            let mut guard = self.state.borrow_mut();
            let State { jam, queue, .. } = &mut *guard;
            if queue.peek_next().is_some_and(|track| track.id == id) {
                return true;
            }
            let Some(jam) = jam.as_mut().filter(|jam| jam.connected()) else {
                return false;
            };
            let Some(guest) = jam.guest_mut() else {
                return false;
            };
            // Found while paused, so it never joined the queue.
            let ahead = guest.ahead.as_ref().filter(|ahead| ahead.id == id);
            if let Some(track) = ahead.and_then(|ahead| ahead.found.clone()) {
                queue.extend(vec![track]);
                None
            } else if guest.looked_ahead {
                return false;
            } else {
                guest.looked_ahead = true;
                Some(guest.tracks.get(&id).cloned())
            }
        };
        let Some(known) = known else {
            self.refresh_queue();
            return true;
        };
        let ticket = self.jam_work.ticket();
        let task = self.look_up_jam_track(id.clone(), known, move |app, found| {
            app.jam_ahead_found(ticket, found);
        });
        let ahead = Ahead {
            id,
            lookup: Some(Lookup { ticket, task }),
            found: None,
            wanted: false,
        };
        if let Some(guest) = self.state.borrow_mut().jam_guest_mut() {
            guest.ahead = Some(ahead);
        }
        false
    }

    fn jam_ahead_found(self: &Rc<Self>, ticket: u64, found: Option<Track>) {
        let may_queue = !self.is_paused() && !self.skips_prefetch();
        let wanted = {
            let mut guard = self.state.borrow_mut();
            let State {
                jam,
                queue,
                playback,
                ..
            } = &mut *guard;
            let Some(guest) = jam.as_mut().and_then(Session::guest_mut) else {
                return;
            };
            let Some(ahead) = guest.ahead.as_mut().filter(|ahead| {
                let lookup = ahead.lookup.as_ref();
                lookup.is_some_and(|lookup| lookup.ticket == ticket)
            }) else {
                return;
            };
            ahead.lookup = None;
            if ahead.wanted {
                let id = ahead.id.clone();
                guest.ahead = None;
                Some((id, found))
            } else {
                ahead.found.clone_from(&found);
                let Some(track) = found else { return };
                guest.keep_track(track.clone());
                let next = guest.next_entry().is_some_and(|e| e.video_id == track.id);
                if !(next && may_queue && playback.started) {
                    return;
                }
                queue.extend(vec![track]);
                None
            }
        };
        match wanted {
            None => {
                self.refresh_queue();
                self.prefetch_next();
            }
            Some((id, None)) => self.look_up_jam_song(id, None),
            Some((id, found)) => self.finish_jam_lookup(&id, found),
        }
    }

    /// Whether a guest's song was unloaded before its end was heard of.
    pub(in crate::app) fn jam_moved_on(&self) -> bool {
        let state = self.state.borrow();
        state.is_jam_guest() && !state.playback.started
    }

    /// The song played through, so on to the next without waiting to hear from the host.
    pub(in crate::app) fn jam_song_ended(self: &Rc<Self>) {
        // A seek held back till now, so the host is likely still on the song.
        let late = self.jam_work.align.running();
        let (again, next) = {
            let state = self.state.borrow();
            let Some(jam) = &state.jam else { return };
            let Some(guest) = jam.guest() else { return };
            // With less left than this it's not worth starting again.
            let again = (state.jam_song_goes_on(SEEK_EVERY.as_secs_f64()))
                .filter(|_| late && !jam.paused_here);
            let follows =
                again.is_none() && jam.connected() && !guest.predicted && state.jam_wants_sound();
            let next = guest.next_entry().filter(|_| follows);
            let next = next.zip(guest.revision).zip(jam.link.relay_now_ms()).map(
                |((entry, queue_rev), at_relay_ms)| jam::State {
                    queue_rev,
                    entry_id: entry.entry_id,
                    position_ms: 0,
                    at_relay_ms,
                    playing: true,
                },
            );
            (again, next)
        };
        if let Some(next) = next {
            return self.follow_jam(next, true);
        }
        if let Some(guest) = self.state.borrow_mut().jam_guest_mut() {
            guest.ended = true;
        }
        self.stop();
        if let Some(state) = again {
            self.follow_jam(state, false);
        }
    }

    /// Takes newly blocked songs out of both queues, leaving the user's own paused one.
    pub(in crate::app) fn filter_jam_playback(self: &Rc<Self>, blocked: impl Fn(&Track) -> bool) {
        // Shared, as `blocked` may read the state too.
        let (songs, rows, current, next) = {
            let state = self.state.borrow();
            let Some(guest) = state.jam_guest() else {
                return;
            };
            let songs = guest.tracks.values().filter(|track| blocked(track));
            let songs: Vec<String> = songs.map(|track| track.id.clone()).collect();
            let own = &guest.saved.queue;
            let playing = own.current_index();
            let rows: Vec<usize> = (own.items().enumerate())
                .filter(|&(row, track)| Some(row) != playing && blocked(track))
                .map(|(row, _)| row)
                .collect();
            (
                songs,
                rows,
                state.queue.current().is_some_and(&blocked),
                state.queue.peek_next().is_some_and(&blocked),
            )
        };
        if let Some(guest) = self.state.borrow_mut().jam_guest_mut() {
            for id in &songs {
                guest.tracks.remove(id);
            }
            guest.saved.queue.remove_many(rows);
        }
        self.persist_soon();
        if next {
            self.cancel_jam_ahead();
        }
        if current {
            self.sit_out_jam_song();
        }
    }

    /// Stays quiet until the host's next song, as this one can't play here.
    pub(in crate::app) fn sit_out_jam_song(self: &Rc<Self>) {
        self.cancel_jam_ahead();
        self.jam_work.start.stop();
        self.jam_work.align.stop();
        if let Some(guest) = self.state.borrow_mut().jam_guest_mut() {
            guest.lookup = None;
            guest.sitting_out = true;
        }
        self.clear_jam_song();
        self.show_jam();
    }

    /// A song lost with the connection starts again from the state that follows.
    pub(super) fn retry_sat_out_jam_song(self: &Rc<Self>) {
        if let Some(guest) = self.state.borrow_mut().jam_guest_mut()
            && guest.sitting_out
        {
            guest.sitting_out = false;
            guest.following = None;
        }
        self.show_jam();
        self.show_jam_entry();
    }

    /// Unloads the song, showing the host's in its place.
    fn clear_jam_song(self: &Rc<Self>) {
        self.stop();
        {
            let state = &mut *self.state.borrow_mut();
            let playback = &mut state.playback;
            playback.generation += 1;
            playback.forget_track();
            playback.resume = None;
            playback.play_recorded = None;
            playback.duration = 0.0;
            state.queue.set(Vec::new(), 0, false);
        }
        self.clear_player();
        self.show_jam_entry();
    }

    /// The host's song, by name alone, while it isn't loaded here.
    pub(super) fn show_jam_entry(self: &Rc<Self>) {
        let (entry, thumb, loading) = {
            let state = self.state.borrow();
            let Some(guest) = state.jam_guest().filter(|_| state.queue.is_empty()) else {
                return;
            };
            let entry = guest.entry().cloned();
            let track = entry.as_ref().and_then(|e| guest.tracks.get(&e.video_id));
            let thumb = track.and_then(|track| track.thumb.clone());
            (entry, thumb, state.is_loading_jam_song())
        };
        let ui = self.ui();
        ui.set_has_track(entry.is_some());
        if let Some(entry) = &entry {
            // The seek bar asks the host for a share of it.
            self.state.borrow_mut().playback.duration = entry.duration_s.into();
            ui.set_np_title(s(entry_title(entry)));
            ui.set_np_artists(s(&entry.artist));
            ui.set_np_duration(entry.duration_s as f32);
        }
        self.show_loading(loading);
        self.refresh_queue();
        self.sync_mini();
        let Some(thumb) = thumb else { return };
        let shown = entry.map(|entry| entry.entry_id);
        self.load_image(Some(thumb), images::PLAYER, move |app, image| {
            let still = {
                let state = app.state.borrow();
                let on = state.jam_guest().and_then(|guest| guest.entry_id);
                state.queue.is_empty() && on == shown
            };
            if still {
                app.ui().set_np_art(image);
                app.sync_mini();
            }
        });
    }

    /// Up next's rows have come on screen without their covers.
    pub(in crate::app) fn load_jam_artwork(self: &Rc<Self>) {
        self.after(&self.jam_work.artwork, ARTWORK_SETTLE, |app| {
            app.fetch_jam_artwork()
        });
    }

    /// Asks YouTube once for every cover missing. A busy host can't have this PC ask
    /// for a whole list on every edit.
    fn fetch_jam_artwork(self: &Rc<Self>) {
        let (ticket, ids) = {
            let mut state = self.state.borrow_mut();
            let Some(jam) = state.jam.as_mut().filter(|jam| jam.connected()) else {
                return;
            };
            let ticket = jam.ticket;
            let Some(guest) = jam.guest_mut() else { return };
            let now = ticks();
            let mut ids: Vec<String> = Vec::new();
            for entry in &guest.queue {
                let id = &entry.video_id;
                if !id.is_empty()
                    && !guest.tracks.contains_key(id)
                    && !ids.contains(id)
                    && !guest.looks_up(id)
                    && guest.artwork.accept(now)
                {
                    ids.push(id.clone());
                }
            }
            (ticket, ids)
        };
        if ids.is_empty() {
            return;
        }
        let api = self.api.clone();
        let ask = async move {
            let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
            api.songs_by_id(&ids).await
        };
        self.spawn(ask, move |app, tracks| {
            let mut tracks = tracks.unwrap_or_else(|e| {
                log::warn!("could not load a Jam's artwork: {e}");
                Vec::new()
            });
            {
                let state = app.state.borrow();
                tracks.retain(|track| track.seeds_radio() && !state.leaves_out(track));
            }
            if tracks.is_empty() || !app.in_jam(ticket) {
                return;
            }
            if let Some(guest) = app.state.borrow_mut().jam_guest_mut() {
                for track in tracks {
                    if guest.queue.iter().any(|entry| entry.video_id == track.id) {
                        guest.keep_track(track);
                    }
                }
            }
            app.refresh_queue();
            app.show_jam_entry();
        });
    }

    /// On the tick, so a paused Jam needs no timer of its own.
    pub(in crate::app) fn check_jam_drift(self: &Rc<Self>) {
        let due = (self.state.borrow_mut().jam_guest_mut()).is_some_and(|guest| {
            let due = guest.last_check.elapsed() >= CHECK_EVERY;
            if due {
                guest.last_check = Instant::now();
            }
            due
        });
        if due {
            self.align_jam();
        }
    }

    /// Plays, pauses and seeks here as the host's last state says, though never often,
    /// as each seek and start costs this PC work.
    pub(in crate::app) fn align_jam(self: &Rc<Self>) {
        let target = {
            let state = self.state.borrow();
            let Some(jam) = state.jam.as_ref().filter(|jam| jam.connected()) else {
                return;
            };
            let Some(guest) = jam.guest() else { return };
            let followed = guest.following.as_ref().map(|(_, id)| id);
            let playing = state.queue.current().map(|track| &track.id);
            if guest.waiting.is_some()
                || guest.ended
                || jam.paused_here
                || playing.is_none()
                || playing != followed
            {
                return;
            }
            let now = jam.link.relay_now_ms();
            now.and_then(|now| guest.state?.target(now, state.playback.duration))
        };
        let Some(target) = target.filter(|_| !self.stopped()) else {
            return;
        };
        let wants_sound = self.state.borrow().jam_wants_sound();
        if !wants_sound && !self.player.is_paused() {
            self.set_local_pause(true);
        }
        let now = Instant::now();
        if (self.position() - target).abs() > DRIFT {
            match self.jam_limit(now, SEEK_EVERY, |guest| &mut guest.last_correction) {
                None => self.move_to(target),
                Some(wait) if !self.jam_work.align.running() => self.align_jam_after(wait),
                Some(_) => {}
            }
        }
        if wants_sound && self.player.is_paused() {
            // A host flicking between play and pause would have this PC start over and over.
            match self.jam_limit(now, RESUME_EVERY, |guest| &mut guest.last_resume) {
                None => self.set_local_pause(false),
                // Sooner than any seek waiting, which is looked at again then.
                Some(wait) => self.align_jam_after(wait),
            }
        }
    }

    /// How long until `last` is `every` ago, or none once it is, which makes it `now`.
    fn jam_limit(
        &self,
        now: Instant,
        every: Duration,
        last: impl FnOnce(&mut Guest) -> &mut Option<Instant>,
    ) -> Option<Duration> {
        let mut state = self.state.borrow_mut();
        let last = last(state.jam_guest_mut()?);
        let since = last.map(|last| now.saturating_duration_since(last));
        let wait = since.and_then(|since| every.checked_sub(since));
        let wait = wait.filter(|wait| !wait.is_zero());
        if wait.is_none() {
            *last = Some(now);
        }
        wait
    }

    fn align_jam_after(self: &Rc<Self>, wait: Duration) {
        self.after(&self.jam_work.align, wait, |app| app.align_jam());
    }

    /// Plays on as the user pressed play themselves, whatever the limits on seeks and resumes.
    pub(super) fn resume_jam_song(self: &Rc<Self>) {
        let (empty, again) = {
            let state = &mut *self.state.borrow_mut();
            let empty = state.queue.is_empty();
            let again = state.jam_song_goes_on(0.0);
            let Some(guest) = state.jam_guest_mut() else {
                return;
            };
            guest.last_correction = None;
            guest.last_resume = None;
            // Ended here, but the host may be on it again.
            (empty, again.filter(|_| guest.ended))
        };
        if let Some(state) = again {
            self.follow_jam(state, false);
        } else if empty {
            self.start_jam_song();
        } else {
            self.align_jam();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_lookups_count_from_playback_for_both_start_limits() {
        let mut starts = Starts::new();
        assert_eq!(starts.wait(0), 0);
        starts.started(10_000);
        assert_eq!(starts.wait(10_999), 1);
        for second in 11..=29 {
            assert_eq!(starts.wait(second * 1_000), 0);
        }
        assert_eq!(starts.wait(60_000), 10_000);
        assert_eq!(starts.wait(70_000), 0);
        starts.started(74_000);
        for second in 75..=93 {
            assert_eq!(starts.wait(second * 1_000), 0);
        }
        assert_eq!(starts.wait(130_000), 4_000);
        assert_eq!(starts.wait(134_000), 0);
    }

    #[test]
    fn at_most_twenty_songs_start_in_any_minute() {
        let mut starts = Starts::new();
        assert_eq!(starts.wait(0), 0);
        assert_eq!(starts.wait(999), 1);
        for second in 1..=19 {
            assert_eq!(starts.wait(second * 1_000), 0);
        }
        assert_eq!(starts.wait(20_000), 40_000);
        assert_eq!(starts.wait(59_999), 1);
        assert_eq!(starts.wait(60_000), 0);
    }
}
