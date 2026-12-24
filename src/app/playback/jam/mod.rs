//! A Jam in the app: joining and leaving one, and what its dialog shows. The host's
//! side is in `host.rs`, a guest's in `guest.rs` and what a guest may do in `controls.rs`.

mod controls;
mod guest;
mod host;
mod room;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use slint::{
    ComponentHandle, Image, Model, ModelRc, Rgb8Pixel, SharedPixelBuffer, Timer, VecModel,
};
use tokio::{
    sync::mpsc::Receiver,
    task::{AbortHandle, JoinHandle},
};

use crate::{
    JamPerson, JamStatus, JamView,
    api::{self, Api, Track},
    app::{App, State, playback::stash::SavedPlayback, s},
    i18n::tr,
    jam::{
        self, Close, Command, Event, Invite, Jam, Member, Message, NAME_LEN, Permissions,
        clean_name, is_private_text,
    },
    settings::Blocked,
};
use guest::Guest;
use host::Host;

/// The longest pasted text looked at as an invite, in bytes.
const LONGEST_INVITE: usize = 340;
/// The white modules a QR code needs around it to be read.
const QR_BORDER: i32 = 4;

/// The Jam this PC hosts or asked to join; dropping it leaves.
pub(in crate::app) struct Session {
    link: Jam,
    ticket: u64,
    status: JamStatus,
    members: Vec<Member>,
    /// Waiting for the host's answer, and lost but maybe back; only a host knows of them.
    pending: Vec<Member>,
    away: Vec<Member>,
    permissions: Permissions,
    locked: bool,
    /// A guest's music is paused on this PC alone.
    paused_here: bool,
    /// The user started something whose device isn't noted yet.
    chose_sound: bool,
    role: Role,
}

enum Role {
    Host(Box<Host>),
    /// Asked to join; the user's own music goes on until the host lets them in.
    Waiting,
    Guest(Box<Guest>),
}

impl Session {
    fn connected(&self) -> bool {
        self.status == JamStatus::Connected
    }

    fn host(&mut self) -> Option<&mut Host> {
        match &mut self.role {
            Role::Host(host) => Some(host),
            _ => None,
        }
    }

    fn guest(&self) -> Option<&Guest> {
        match &self.role {
            Role::Guest(guest) => Some(guest),
            _ => None,
        }
    }

    fn guest_mut(&mut self) -> Option<&mut Guest> {
        match &mut self.role {
            Role::Guest(guest) => Some(guest),
            _ => None,
        }
    }

    /// The user's own playback, while a guest.
    pub(in crate::app) fn saved_playback(&self) -> Option<&SavedPlayback> {
        Some(&self.guest()?.saved)
    }

    pub(in crate::app) fn saved_playback_mut(&mut self) -> Option<&mut SavedPlayback> {
        Some(&mut self.guest_mut()?.saved)
    }

    fn own_slot(&self) -> Option<u8> {
        match &self.role {
            Role::Host(_) => Some(0),
            Role::Waiting => None,
            Role::Guest(guest) => guest.slot,
        }
    }

    fn name_of(&self, slot: u8) -> &str {
        let mut known = self.members.iter().chain(&self.away);
        known.find(|m| m.slot == slot).map_or("", |m| &m.name)
    }

    fn send(&self, message: Message, to: Option<u8>) {
        self.link.send(Command::Send(message, to));
    }
}

/// A look-up under way, dropped with whatever waits on it.
struct Lookup {
    /// Tells its answer from an earlier one's, as an abort can miss one already waiting.
    ticket: u64,
    task: AbortHandle,
}

impl Drop for Lookup {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The timers and odds and ends a Jam needs outside `State`.
#[derive(Default)]
pub(in crate::app) struct Work {
    tickets: Cell<u64>,
    /// The invite that opened the dialog, until it closes, as a denied one can ask again.
    invite: RefCell<Option<Invite>>,
    /// Gathers a host's changes into one update, told of the position it was at and when.
    publish: Timer,
    publish_from: Cell<Option<(f64, i64)>>,
    /// Waits out the limit on songs started.
    start: Timer,
    /// Waits out the limit on seeks and resumes.
    align: Timer,
    /// Pauses here should the host never answer.
    patience: Timer,
    artwork: Timer,
}

impl Work {
    fn ticket(&self) -> u64 {
        self.tickets.set(self.tickets.get() + 1);
        self.tickets.get()
    }

    fn stop(&self) {
        for timer in [
            &self.publish,
            &self.start,
            &self.align,
            &self.patience,
            &self.artwork,
        ] {
            timer.stop();
        }
    }
}

impl State {
    fn jam_host(&self) -> Option<&Host> {
        match &self.jam.as_ref()?.role {
            Role::Host(host) => Some(host),
            _ => None,
        }
    }

    fn jam_guest(&self) -> Option<&Guest> {
        self.jam.as_ref()?.guest()
    }

    fn jam_guest_mut(&mut self) -> Option<&mut Guest> {
        self.jam.as_mut()?.guest_mut()
    }

    /// In a friend's Jam, whose songs play instead of the user's.
    pub(in crate::app) fn is_jam_guest(&self) -> bool {
        self.jam_guest().is_some()
    }

    /// Everyone hears the same second, so nothing may change this PC's pace.
    pub(in crate::app) fn syncs_jam(&self) -> bool {
        self.is_jam_guest() || self.jam_host().is_some_and(|host| host.invite.is_some())
    }

    /// The song playing was added by a Jam's guest.
    pub(in crate::app) fn guest_added_song(&self) -> bool {
        let current = self.queue.current_index();
        current.is_some_and(|index| self.queue.origin(index).is_some())
    }

    /// Whether `id`, playing or next, was picked by someone else in a Jam, so nothing
    /// of the user's own, as their files or picked versions, stands in for it.
    pub(in crate::app) fn is_jam_selection(&self, id: &str) -> bool {
        let picked = |index: usize| {
            let same = self.queue.get(index).is_some_and(|t| t.id == id);
            same && self.queue.origin(index).is_some()
        };
        self.is_jam_guest()
            || self.queue.current_index().is_some_and(picked)
            || self.queue.next_index(false).is_some_and(picked)
    }

    /// Whether a song loading now should sound once it can.
    pub(in crate::app) fn jam_wants_sound(&self) -> bool {
        let Some(jam) = &self.jam else { return true };
        match &jam.role {
            Role::Host(host) => !host.needs_resume,
            Role::Waiting => true,
            Role::Guest(guest) => !jam.paused_here && guest.host_plays(),
        }
    }

    /// The host's last word, should it put them over `left` seconds from the song's end.
    fn jam_song_goes_on(&self, left: f64) -> Option<jam::State> {
        let jam = self.jam.as_ref()?;
        let to = jam.guest()?.state?;
        let duration = self.playback.duration;
        let at = to.target(jam.link.relay_now_ms()?, duration)?;
        (at + left < duration).then_some(to)
    }

    /// The user started something themselves, so their guests may too, and a pause
    /// made while waiting to be let in no longer counts.
    pub(in crate::app) fn resume_jam_sound(&mut self) {
        let Some(jam) = &mut self.jam else { return };
        jam.chose_sound = true;
        match &mut jam.role {
            Role::Host(host) => host.needs_resume = false,
            Role::Waiting => jam.paused_here = false,
            Role::Guest(_) => {}
        }
    }
}

/// `id` as YouTube has it, unless it's no song or, with `spared` given, made by AI.
async fn checked_track(
    api: Api,
    id: String,
    known: Option<Track>,
    spared: Option<Blocked>,
) -> api::Result<Option<Track>> {
    let track = match known {
        Some(track) => Some(track),
        None => (api.songs_by_id(&[id.as_str()]).await?.into_iter()).find(|t| t.id == id),
    };
    let Some(track) = track.filter(Track::seeds_radio) else {
        return Ok(None);
    };
    if let Some(spared) = spared
        && !track.video
        && !track.artists.iter().any(|a| spared.matches(a))
        && api.ai_labelled(&id).await?
    {
        return Ok(None);
    }
    Ok(Some(track))
}

fn notice(reason: Close) -> &'static str {
    match reason {
        Close::Ended => tr!("The Jam has ended"),
        Close::HostGone | Close::Expired => tr!("The Jam timed out"),
        Close::Removed | Close::Denied | Close::Locked => {
            tr!("The host isn't accepting you into this Jam")
        }
        Close::Full => tr!("This Jam is full"),
        Close::Flooding => tr!("Too many Jam requests"),
        Close::UpgradeNeeded => tr!("Update Lily to join this Jam"),
        Close::Unavailable | Close::NoSuchRoom => tr!("This Jam is unavailable"),
    }
}

/// The invite as a QR code, a pixel a module.
fn invite_code(invite: &Invite) -> Image {
    use qrcodegen::{QrCode, QrCodeEcc};
    let Ok(code) = QrCode::encode_text(&invite.app_link(), QrCodeEcc::Medium) else {
        return Image::default();
    };
    let side = code.size() + 2 * QR_BORDER;
    let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(side as u32, side as u32);
    for (at, pixel) in (0..).zip(pixels.make_mut_slice()) {
        let dark = code.get_module(at % side - QR_BORDER, at / side - QR_BORDER);
        let shade = if dark { 0 } else { 255 };
        *pixel = Rgb8Pixel::new(shade, shade, shade);
    }
    Image::from_rgb8(pixels)
}

impl App {
    /// Fills in the Jam dialog's name and answers its questions.
    pub(in crate::app) fn bind_jam(self: &Rc<Self>) {
        let ui = self.ui();
        let view = ui.global::<JamView>();
        view.on_check_invite(|link| {
            link.len() <= LONGEST_INVITE && Invite::from_link(&link).is_some()
        });
        view.on_clean_name(|name| {
            if name.len() > NAME_LEN || is_private_text(&name) {
                s(clean_name(&name))
            } else {
                name
            }
        });
        view.on_initial(|name| {
            let first = name.trim().chars().next();
            first.map_or_else(Default::default, |c| s(c.to_uppercase().to_string()))
        });
        let weak = Rc::downgrade(self);
        view.on_is_here(move |person, _| {
            weak.upgrade().is_some_and(|app| {
                // Slint may ask while the state is being changed.
                (app.state.try_borrow()).is_ok_and(|state| {
                    let jam = state.jam.as_ref();
                    jam.is_some_and(|jam| {
                        !person.name.is_empty() && {
                            u8::try_from(person.slot)
                                .is_ok_and(|slot| jam.name_of(slot) == person.name.as_str())
                        }
                    })
                })
            })
        });
        self.show_jam_name();
    }

    fn show_jam_name(&self) {
        let name = s(&self.state.borrow().settings.jam_name);
        self.ui().global::<JamView>().set_name(name);
    }

    /// An invite's link was opened. Asks first, as anyone can send one.
    pub(in crate::app) fn open_jam_invite(&self, invite: Invite) {
        *self.jam_work.invite.borrow_mut() = Some(invite);
        self.ui().global::<JamView>().invoke_show(true);
    }

    pub(in crate::app) fn forget_jam_invite(&self) {
        *self.jam_work.invite.borrow_mut() = None;
    }

    pub(in crate::app) fn start_jam(self: &Rc<Self>, name: &str) {
        if !self.may_connect_jam() {
            return;
        }
        let host = self.save_jam_name(name);
        let ticket = self.jam_work.ticket();
        // The ticket is this run's alone, as the queue forgets rooms on a restart.
        let role = Role::Host(Box::new(Host::new(ticket as u32)));
        let link = Jam::host(&self.rt);
        self.connect_jam(link, ticket, role, vec![host]);
    }

    /// Asks to join through `link`, or the invite that opened the dialog when empty.
    pub(in crate::app) fn join_jam(self: &Rc<Self>, name: &str, link: &str) {
        let invite = if link.is_empty() {
            self.jam_work.invite.borrow().clone()
        } else {
            Invite::from_link(link)
        };
        let Some(invite) = invite else {
            return self.toast(notice(Close::Unavailable));
        };
        if !self.may_connect_jam() {
            return;
        }
        let link = Jam::join(&self.rt, invite, &self.save_jam_name(name).name);
        self.connect_jam(link, self.jam_work.ticket(), Role::Waiting, Vec::new());
    }

    fn may_connect_jam(self: &Rc<Self>) -> bool {
        let busy = self.state.borrow().jam.is_some()
            || self.casting.borrow().is_some()
            || self.story_soundtrack_active();
        if busy {
            self.toast(tr!("Stop casting or close Replay before joining a Jam"));
        }
        !busy
    }

    /// Keeps the name for next time, and returns this PC under it as others see it.
    fn save_jam_name(&self, name: &str) -> Member {
        let name = clean_name(name);
        let own = Member::new(0, &name);
        self.update_settings(|s| s.jam_name = name);
        self.show_jam_name();
        own
    }

    fn connect_jam(
        self: &Rc<Self>,
        (link, mut events): (Jam, Receiver<Event>),
        ticket: u64,
        role: Role,
        members: Vec<Member>,
    ) {
        let session = Session {
            link,
            ticket,
            status: JamStatus::Connecting,
            permissions: Permissions {
                add: matches!(role, Role::Host(_)),
                control: false,
            },
            members,
            pending: Vec::new(),
            away: Vec::new(),
            locked: false,
            paused_here: false,
            chose_sound: false,
            role,
        };
        self.state.borrow_mut().jam = Some(session);
        // Others may start the sound here from now on.
        self.player.watch_device(true);
        self.ui()
            .global::<JamView>()
            .set_invite_code(Image::default());
        self.show_jam_people();
        self.show_jam();
        // Registered once, so `publish_jam` can start it again from `&self`.
        self.after(&self.jam_work.publish, host::PUBLISH_AFTER, |app| {
            app.publish_now(app.jam_work.publish_from.take(), None);
        });
        self.jam_work.publish.stop();
        let weak = Rc::downgrade(self);
        let _ = slint::spawn_local(async move {
            let still = || weak.upgrade().filter(|app| app.in_jam(ticket));
            while let Some(event) = events.recv().await {
                let Some(app) = still() else { return };
                app.on_jam_event(event);
            }
            if let Some(app) = still() {
                app.leave_jam();
            }
        });
    }

    fn in_jam(&self, ticket: u64) -> bool {
        (self.state.borrow().jam.as_ref()).is_some_and(|jam| jam.ticket == ticket)
    }

    /// Leaves the Jam, or ends it for everyone as its host, and gives a guest their own
    /// queue back. Returns the goodbye, which quitting waits for.
    pub(in crate::app) fn leave_jam(self: &Rc<Self>) -> Option<JoinHandle<()>> {
        let (synced, guest) = {
            let state = self.state.borrow();
            state.jam.as_ref()?;
            (state.syncs_jam(), state.is_jam_guest())
        };
        self.jam_work.stop();
        if guest {
            // While still a guest, so nothing of theirs counts as the user's own.
            self.stop();
        }
        let Session { link, role, .. } = self.state.borrow_mut().jam.take()?;
        let hosted = matches!(role, Role::Host(_));
        self.player.watch_device(false);
        if let Role::Guest(guest) = role {
            self.finish_jam_guest(*guest);
        }
        self.ui().global::<JamView>().set_active(false);
        self.refresh_jam_credits();
        self.sync_mini();
        if synced {
            self.apply_skip_silence();
            self.apply_speed();
            if hosted && !self.quit_done.get() {
                self.prefetch_next();
            }
        }
        Some(link.leave())
    }

    fn on_jam_event(self: &Rc<Self>, event: Event) {
        match event {
            Event::Waiting => self.set_jam_status(JamStatus::Waiting),
            Event::Reconnecting | Event::HostAway => {
                self.set_jam_status(if event == Event::HostAway {
                    JamStatus::HostAway
                } else {
                    JamStatus::Reconnecting
                });
                self.wait_for_jam_host();
            }
            Event::Closed(reason) => {
                self.leave_jam();
                self.toast(notice(reason));
            }
            Event::Connected | Event::HostBack => {
                let waiting = (self.state.borrow().jam.as_ref())
                    .is_some_and(|jam| matches!(jam.role, Role::Waiting));
                self.set_jam_status(JamStatus::Connected);
                if waiting {
                    self.begin_jam_guest();
                } else {
                    self.retry_sat_out_jam_song();
                }
            }
            Event::Message(message, slot) => {
                if self.state.borrow().is_jam_guest() {
                    self.receive_jam_guest(message);
                } else {
                    self.receive_jam_host(message, slot);
                }
            }
            event => self.on_jam_host_event(event),
        }
    }

    fn set_jam_status(&self, status: JamStatus) {
        if let Some(jam) = &mut self.state.borrow_mut().jam {
            jam.status = status;
        }
        self.show_jam();
    }

    /// Looks up a song someone else named, handing over nothing if it can't play here.
    fn look_up_jam_track(
        self: &Rc<Self>,
        id: String,
        known: Option<Track>,
        done: impl FnOnce(&Rc<Self>, Option<Track>) + 'static,
    ) -> AbortHandle {
        let spared = {
            let settings = &self.state.borrow().settings;
            (settings.block_ai).then(|| settings.spared_artists.clone())
        };
        self.spawn(
            checked_track(self.api.clone(), id, known, spared),
            move |app, found| {
                let found = found.unwrap_or_else(|e| {
                    log::warn!("could not look up a Jam's song: {e}");
                    None
                });
                let found = found.filter(|t| !app.state.borrow().leaves_out(t));
                done(app, found);
            },
        )
    }

    /// Shows who is in the Jam, and who may join or be back.
    fn show_jam_people(&self) {
        let people = {
            let state = self.state.borrow();
            let Some(jam) = &state.jam else { return };
            let own = jam.own_slot();
            [&jam.members, &jam.away, &jam.pending].map(|list| {
                let people = list.iter().map(|m| JamPerson {
                    slot: m.slot.into(),
                    name: s(&m.name),
                    you: Some(m.slot) == own,
                });
                ModelRc::new(VecModel::from(people.collect::<Vec<_>>()))
            })
        };
        let ui = self.ui();
        let view = ui.global::<JamView>();
        let [members, away, pending] = people;
        view.set_members(members);
        view.set_away(away);
        view.set_pending(pending);
        view.set_people_revision(view.get_people_revision().wrapping_add(1));
        self.refresh_jam_credits();
    }

    /// Shows everything else about the Jam, the song through `sync_mini`.
    fn show_jam(&self) {
        let ui = self.ui();
        let view = ui.global::<JamView>();
        let (status, awaiting, is_host, locked, permissions, paused_here, sitting_out) = {
            let state = self.state.borrow();
            let Some(jam) = &state.jam else { return };
            (
                jam.status,
                matches!(jam.role, Role::Waiting),
                matches!(jam.role, Role::Host(_)),
                jam.locked,
                jam.permissions,
                jam.paused_here,
                jam.guest().is_some_and(|guest| guest.sitting_out),
            )
        };
        view.set_status(status);
        view.set_awaiting(awaiting);
        view.set_is_host(is_host);
        view.set_locked(locked);
        view.set_can_add(permissions.add);
        view.set_can_control(permissions.control);
        view.set_paused_here(paused_here);
        view.set_sitting_out(sitting_out);
        view.set_active(true);
        self.sync_mini();
    }

    /// Reads again the Up next rows that name who added them, as names come and go.
    fn refresh_jam_credits(&self) {
        let rows: Vec<usize> = {
            let state = self.state.borrow();
            if state.is_jam_guest() {
                (0..self.queue_model.row_count()).collect()
            } else {
                let queue = &state.queue;
                (0..queue.len())
                    .filter(|&row| queue.origin(row).is_some())
                    .collect()
            }
        };
        for row in rows {
            self.queue_model.changed(row);
        }
    }

    /// Copies the invite for friends, kept out of clipboard history and other devices.
    pub(in crate::app) fn copy_jam_link(self: &Rc<Self>) {
        let link = {
            let state = self.state.borrow();
            let invite = state.jam_host().and_then(|host| host.invite.as_ref());
            let shareable = (state.jam.as_ref()).is_some_and(|jam| jam.connected() && !jam.locked);
            invite.filter(|_| shareable).map(Invite::share_link)
        };
        let Some(link) = link else { return };
        match copy_privately(&link) {
            Ok(()) => self.toast(tr!("Link copied")),
            Err(e) => self.toast(tr!("Couldn't copy the link: {}", e)),
        }
    }
}

fn copy_privately(text: &str) -> clipboard_win::SysResult<()> {
    use clipboard_win::{Clipboard, raw};
    let _open = Clipboard::new_attempts(10)?;
    raw::set_string(text)?;
    // Present, the first keeps it from every monitor; 0 says no to the others.
    for (format, value) in [
        ("ExcludeClipboardContentFromMonitorProcessing", 1u32),
        ("CanIncludeInClipboardHistory", 0),
        ("CanUploadToCloudClipboard", 0),
    ] {
        if let Some(format) = raw::register_format(format) {
            raw::set_without_clear(format.get(), &value.to_ne_bytes())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invites_code_has_a_white_border_and_dark_corners() {
        let link = "lily://jam/AUBBQkNERUZHSElKS0xNTk-PQMWtto8lYkrlshTqdnpuyU2CnT17XhrRum8-ITgoXw";
        let code = invite_code(&Invite::from_link(link).unwrap());
        let code = code.to_rgb8().unwrap();
        let (side, pixels) = (code.width() as usize, code.as_slice());
        let at = |x: usize, y: usize| pixels[y * side + x].r;
        assert!((0..side).all(|i| (0..4).all(|edge| at(i, edge) == 255 && at(edge, i) == 255)));
        assert_eq!((at(4, 4), at(side - 5, 4), at(4, side - 5)), (0, 0, 0));
    }
}
