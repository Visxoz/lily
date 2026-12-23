//! Hosting a Jam: who may join, what they're told and what they ask for.

use std::{
    collections::{HashMap, VecDeque},
    rc::Rc,
    time::Duration,
};

use slint::ComponentHandle;

use super::{Lookup, Role, invite_code, room::Room};
use crate::{
    JamStatus, JamView,
    api::{self, Track},
    app::{App, State, playback::sleep::Sleep},
    jam::{
        self, Action, Command, DAY_S, Entry, Event, Invite, Member, Message, Permissions,
        QUEUE_LIMIT, Refusal, ticks,
    },
    queue::Repeat,
};

/// Long enough to send one update for a skip's several changes.
pub(super) const PUBLISH_AFTER: Duration = Duration::from_millis(50);
/// A guest's songs still being looked up.
const LOOKUP_LIMIT: usize = 5;

pub(super) struct Host {
    pub(super) invite: Option<Invite>,
    pub(super) room: Room,
    /// The music stopped by itself, as when headphones are unplugged, so no guest may
    /// start it again until the user does.
    pub(super) needs_resume: bool,
    /// Set while a guest's request is carried out.
    pub(super) acting: bool,
    additions: HashMap<u8, Additions>,
}

/// The songs a guest asked for, looked up one at a time so a slow answer can't reorder
/// them. A look-up runs while any wait, unless an Undo holds them back.
#[derive(Default)]
struct Additions {
    /// Each with whether it plays next.
    waiting: VecDeque<(String, bool)>,
    lookup: Option<Lookup>,
}

impl Host {
    pub(super) fn new(id: u32) -> Self {
        Self {
            invite: None,
            room: Room::new(id),
            needs_resume: false,
            acting: false,
            additions: HashMap::new(),
        }
    }
}

impl State {
    /// A guest's request is being carried out, which isn't the user's own doing.
    pub(in crate::app) fn jam_guest_acting(&self) -> bool {
        self.jam_host().is_some_and(|host| host.acting)
    }

    /// What guests may see of the queue from the song playing on. Uploads, episodes and
    /// local files go without a name, and guests sit them out.
    fn jam_window(&self, host: &Host) -> Vec<Entry> {
        let queue = &self.queue;
        let start = queue.current_index().unwrap_or(queue.len());
        // Guests move on by themselves, so what this PC won't play next is left out.
        let staying = queue.repeat == Repeat::One || self.sleep == Some(Sleep::EndOfSong);
        let limit = if staying { 1 } else { QUEUE_LIMIT };
        let entry = |(row, track): (usize, &Track)| {
            let id = u32::try_from(queue.uid(row)?).ok()?;
            let added_by = host.room.credit(queue.origin(row));
            if !(track.seeds_radio() && api::is_video_id(&track.id)) {
                return Some(Entry::new(id, String::new(), "", "", 0, false, added_by));
            }
            Some(Entry::new(
                id,
                track.id.clone(),
                &track.title,
                &track.artist_names(),
                track.duration.unwrap_or(0).min(DAY_S),
                track.video,
                added_by,
            ))
        };
        let rows = queue.items().enumerate().skip(start).take(limit);
        rows.filter_map(entry).collect()
    }
}

impl App {
    pub(super) fn on_jam_host_event(self: &Rc<Self>, event: Event) {
        match event {
            Event::Hosting(invite) => self.jam_opened(&invite),
            Event::Knock(member) => {
                if let Some(jam) = &mut self.state.borrow_mut().jam
                    && !jam.pending.contains(&member)
                {
                    jam.pending.push(member);
                }
                self.show_jam_people();
            }
            Event::Joined(member) => self.jam_guest_joined(member),
            Event::Away(slot) => self.jam_guest_left(slot, true),
            Event::Left(slot) => self.jam_guest_left(slot, false),
            Event::Locked(on) => {
                if let Some(jam) = &mut self.state.borrow_mut().jam {
                    jam.locked = on;
                }
                self.show_jam();
            }
            // Either side's, handled before.
            _ => {}
        }
    }

    /// The room is open, or this PC is back in it.
    fn jam_opened(self: &Rc<Self>, invite: &Invite) {
        let first = {
            let mut state = self.state.borrow_mut();
            let Some(jam) = &mut state.jam else { return };
            jam.status = JamStatus::Connected;
            let Some(host) = jam.host() else { return };
            host.invite.replace(invite.clone()).is_none()
        };
        if first {
            self.ui()
                .global::<JamView>()
                .set_invite_code(invite_code(invite));
            self.set_loop(-1.0, -1.0);
            self.unqueue_next();
            self.apply_skip_silence();
            self.apply_speed();
            self.prefetch_sung();
        }
        self.show_jam();
    }

    fn jam_guest_joined(&self, member: Member) {
        let slot = member.slot;
        {
            let mut state = self.state.borrow_mut();
            let Some(jam) = &mut state.jam else { return };
            if !(jam.host()).is_some_and(|host| host.room.set_connected(slot, true)) {
                return;
            }
            jam.away.retain(|m| m.slot != slot);
            if !jam.members.contains(&member) {
                jam.members.push(member);
            }
        }
        self.send_jam_roster(None);
        self.publish_now(None, Some(slot));
        self.show_jam_people();
    }

    /// A guest left, or only lost their connection when `away`.
    fn jam_guest_left(&self, slot: u8, away: bool) {
        let was_member = {
            let mut state = self.state.borrow_mut();
            let Some(jam) = &mut state.jam else { return };
            let Some(host) = jam.host() else { return };
            host.additions.remove(&slot);
            if away && !host.room.set_connected(slot, false) {
                return;
            }
            if !away {
                host.room.remove(slot);
                jam.away.retain(|m| m.slot != slot);
                jam.pending.retain(|m| m.slot != slot);
            }
            let at = jam.members.iter().position(|m| m.slot == slot);
            let member = at.map(|at| jam.members.remove(at));
            let was_member = member.is_some();
            jam.away.extend(member.filter(|_| away));
            was_member
        };
        if was_member {
            self.send_jam_roster(None);
        }
        self.show_jam_people();
    }

    pub(in crate::app) fn decide_jam_request(&self, slot: u8, approve: bool) {
        {
            let mut state = self.state.borrow_mut();
            let Some(jam) = state.jam.as_mut().filter(|jam| jam.connected()) else {
                return;
            };
            let Some(at) = jam.pending.iter().position(|m| m.slot == slot) else {
                return;
            };
            let member = jam.pending.remove(at);
            let approved = approve && jam.host().is_some_and(|host| host.room.approve(slot));
            if approved {
                jam.away.push(member);
            }
            jam.link.send(if approved {
                Command::Approve(slot)
            } else {
                Command::Deny(slot)
            });
        }
        self.show_jam_people();
    }

    /// Takes a guest out, unless their slot is someone else's by now.
    pub(in crate::app) fn remove_jam_guest(&self, slot: u8, name: &str) {
        {
            let state = self.state.borrow();
            let Some(jam) = &state.jam else { return };
            if slot == 0 || !matches!(jam.role, Role::Host(_)) || jam.name_of(slot) != name {
                return;
            }
            jam.link.send(Command::Remove(slot));
        }
        self.jam_guest_left(slot, false);
    }

    pub(in crate::app) fn set_jam_locked(&self, on: bool) {
        {
            let mut state = self.state.borrow_mut();
            let jam = state.jam.as_mut().filter(|jam| jam.connected());
            if let Some(jam) = jam.filter(|jam| matches!(jam.role, Role::Host(_))) {
                jam.locked = on;
                if on {
                    jam.pending.clear();
                }
                jam.link.send(Command::Lock(on));
            }
        }
        self.show_jam_people();
        self.show_jam();
    }

    pub(in crate::app) fn set_jam_permissions(&self, change: impl FnOnce(&mut Permissions)) {
        {
            let mut state = self.state.borrow_mut();
            let jam = state.jam.as_mut().filter(|jam| jam.connected());
            if let Some(jam) = jam.filter(|jam| matches!(jam.role, Role::Host(_))) {
                change(&mut jam.permissions);
                if !jam.permissions.add
                    && let Some(host) = jam.host()
                {
                    host.additions.clear();
                }
            }
        }
        self.send_jam_roster(None);
        self.show_jam();
    }

    fn send_jam_roster(&self, to: Option<u8>) {
        let state = self.state.borrow();
        let hosted = (state.jam.as_ref()).filter(|jam| matches!(jam.role, Role::Host(_)));
        if let Some(jam) = hosted.filter(|jam| jam.members.len() > 1) {
            let roster = Message::Roster {
                members: jam.members.clone(),
                permissions: jam.permissions,
                recipient: 0,
            };
            jam.send(roster, to);
        }
    }

    /// Does what a guest asked for, or tells them why not.
    pub(super) fn receive_jam_host(self: &Rc<Self>, message: Message, slot: u8) {
        let Message::Request { entry_id, action } = message else {
            return;
        };
        let checked = {
            let mut guard = self.state.borrow_mut();
            let State { jam, queue, .. } = &mut *guard;
            let Some(jam) = jam.as_mut().filter(|jam| jam.connected()) else {
                return;
            };
            let mut permissions = jam.permissions;
            let Some(host) = jam.host().filter(|host| host.room.allows(slot)) else {
                return;
            };
            permissions.control &= !host.needs_resume;
            let current = queue.current_uid().and_then(|uid| u32::try_from(uid).ok());
            (host.room).check(&action, slot, entry_id, current, permissions, ticks())
        };
        let done = checked.and_then(|()| {
            self.set_jam_guest_acting(true);
            let done = self.do_for_jam_guest(action, slot);
            self.set_jam_guest_acting(false);
            done
        });
        if let Err(refusal) = done {
            self.refuse_jam_guest(refusal, slot);
        }
    }

    fn set_jam_guest_acting(&self, on: bool) {
        if let Some(host) = self.state.borrow_mut().jam.as_mut().and_then(|j| j.host()) {
            host.acting = on;
        }
    }

    fn refuse_jam_guest(&self, refusal: Refusal, slot: u8) {
        if let Some(jam) = &self.state.borrow().jam {
            jam.send(Message::Refused(refusal), Some(slot));
        }
    }

    fn do_for_jam_guest(self: &Rc<Self>, action: Action, slot: u8) -> Result<(), Refusal> {
        match action {
            Action::Play if self.stopped() => self.toggle_play(),
            Action::Play => self.set_paused(false),
            Action::Pause => self.set_paused(true),
            // A radio still loading could start playing once they may no longer ask.
            Action::Next if self.state.borrow().queue.peek_skip().is_none() => {
                return Err(Refusal::Unavailable);
            }
            Action::Next => self.skip(),
            Action::Previous => self.previous(),
            Action::Seek(ms) => self.seek_to(f64::from(ms) / 1_000.0),
            Action::Jump(id) => {
                let row = self.state.borrow().queue.find_uid(id.into());
                self.play_queued(row.ok_or(Refusal::Stale)?);
            }
            Action::Resync => {
                self.send_jam_roster(Some(slot));
                self.publish_now(None, Some(slot));
            }
            Action::Add { video_id, next } => return self.queue_jam_addition(video_id, next, slot),
        }
        Ok(())
    }

    fn queue_jam_addition(
        self: &Rc<Self>,
        id: String,
        next: bool,
        slot: u8,
    ) -> Result<(), Refusal> {
        {
            let mut guard = self.state.borrow_mut();
            let State { jam, queue, .. } = &mut *guard;
            let host = jam.as_mut().and_then(|jam| jam.host());
            let host = host.ok_or(Refusal::Unavailable)?;
            if let Some(refusal) = host.room.refusal(&id, slot, queue) {
                return Err(refusal);
            }
            let waiting = &mut host.additions.entry(slot).or_default().waiting;
            if waiting.len() >= LOOKUP_LIMIT {
                return Err(Refusal::Limit);
            }
            if waiting.iter().any(|(waits, _)| *waits == id) {
                return Err(Refusal::Duplicate);
            }
            waiting.push_back((id, next));
        }
        self.look_up_jam_addition(slot);
        Ok(())
    }

    /// Goes on with the songs that waited on an Undo.
    pub(in crate::app) fn look_up_jam_additions(self: &Rc<Self>) {
        let slots: Vec<u8> = (self.state.borrow().jam_host())
            .map(|host| host.additions.keys().copied().collect())
            .unwrap_or_default();
        for slot in slots {
            self.look_up_jam_addition(slot);
        }
    }

    /// Looks up the next song `slot` asked for, unless one is still on its way or adding
    /// it would stop the host's Undo.
    fn look_up_jam_addition(self: &Rc<Self>, slot: u8) {
        if self.queue_edit_held() {
            return;
        }
        let id = {
            let state = self.state.borrow();
            let additions = state.jam_host().and_then(|host| host.additions.get(&slot));
            let idle = additions.filter(|a| a.lookup.is_none());
            idle.and_then(|a| Some(a.waiting.front()?.0.clone()))
        };
        let Some(id) = id else { return };
        let ticket = self.jam_work.ticket();
        let task = self.look_up_jam_track(id, None, move |app, found| {
            app.jam_addition_found(slot, ticket, found);
        });
        let lookup = Lookup { ticket, task };
        let mut state = self.state.borrow_mut();
        let host = state.jam.as_mut().and_then(|jam| jam.host());
        if let Some(additions) = host.and_then(|host| host.additions.get_mut(&slot)) {
            additions.lookup = Some(lookup);
        }
    }

    fn jam_addition_found(self: &Rc<Self>, slot: u8, ticket: u64, found: Option<Track>) {
        let held = self.queue_edit_held();
        let added = {
            let mut guard = self.state.borrow_mut();
            let State {
                jam,
                queue,
                playback,
                ..
            } = &mut *guard;
            let Some(host) = jam.as_mut().and_then(|jam| jam.host()) else {
                return;
            };
            // Taken back, or a later one's by now.
            let asked = |a: &&mut Additions| a.lookup.as_ref().is_some_and(|l| l.ticket == ticket);
            let Some(additions) = host.additions.get_mut(&slot).filter(asked) else {
                return;
            };
            additions.lookup = None;
            if held {
                return;
            }
            let Some((id, next)) = additions.waiting.pop_front() else {
                return;
            };
            match (found, host.room.refusal(&id, slot, queue)) {
                (Some(track), None) => {
                    let first = queue.is_empty().then(|| track.clone());
                    if first.is_some() {
                        playback.duration = track.seconds();
                    }
                    let row = queue.enqueue([track], next);
                    queue.mark_origin([row], host.room.origin(slot));
                    Ok((row, first))
                }
                (None, _) => Err(Refusal::Unavailable),
                (_, Some(refusal)) => Err(refusal),
            }
        };
        match added {
            Ok((row, first)) => {
                // Only shown, as adding a song never lets a guest start the host's sound.
                if let Some(track) = first {
                    self.present_paused(&track, 0.0);
                }
                self.queue_inserted(row);
            }
            Err(refusal) => self.refuse_jam_guest(refusal, slot),
        }
        self.look_up_jam_addition(slot);
    }

    /// Tells the guests soon what plays and where, now at `position`.
    pub(in crate::app) fn publish_jam(&self, position: f64) {
        let now = {
            let state = self.state.borrow();
            let jam = state.jam.as_ref().filter(|jam| {
                matches!(jam.role, Role::Host(_)) && jam.connected() && jam.members.len() > 1
            });
            jam.and_then(|jam| jam.link.relay_now_ms())
        };
        if let Some(now) = now {
            self.jam_work.publish_from.set(Some((position, now)));
            self.jam_work.publish.restart();
        }
    }

    /// On the tick: a stall, or its end, reaches the guests too.
    pub(in crate::app) fn check_jam_stall(&self, position: f64) {
        let told = (self.state.borrow().jam_host()).map(|host| host.room.said_playing());
        if told.is_some_and(|told| told != self.is_playing_now()) {
            self.publish_jam(position);
        }
    }

    /// Sends what changed since the last time, or everything when `to` a guest who just
    /// joined. `from` is a position and the moment on the relay's clock it was at.
    pub(super) fn publish_now(&self, from: Option<(f64, i64)>, to: Option<u8>) {
        let position = from.map_or_else(|| self.position(), |(position, _)| position);
        let playing = self.is_playing_now();
        if to.is_some() {
            self.jam_work.publish.stop();
        }
        let entries = {
            let state = self.state.borrow();
            let Some(host) = state.jam_host() else { return };
            state.jam_window(host)
        };
        let mut state = self.state.borrow_mut();
        let Some(jam) = state.jam.as_mut().filter(|jam| jam.connected()) else {
            return;
        };
        let Some(at_relay_ms) = from.map(|(_, at)| at).or_else(|| jam.link.relay_now_ms()) else {
            return;
        };
        let current = entries.first().map(|entry| entry.entry_id);
        let mut messages = Vec::with_capacity(2);
        {
            let Some(host) = jam.host() else { return };
            let changed = host.room.update(entries, to.is_some());
            if changed || to.is_some() {
                let queue = Message::Queue {
                    rev: host.room.revision(),
                    entries: host.room.window().to_vec(),
                };
                messages.push((queue, to.filter(|_| !changed)));
            }
            let position_ms = (position.clamp(0.0, f64::from(DAY_S)) * 1_000.0).round() as u32;
            let state = jam::State {
                queue_rev: host.room.revision(),
                entry_id: current.unwrap_or(0),
                position_ms,
                at_relay_ms,
                playing: playing && current.is_some(),
            };
            let changed = host.room.changed(state);
            if changed || to.is_some() {
                messages.push((Message::State(state), to.filter(|_| !changed)));
            }
        }
        for (message, to) in messages {
            jam.send(message, to);
        }
    }
}
