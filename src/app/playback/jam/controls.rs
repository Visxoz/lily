//! The controls as a guest: pausing here, and everything else asked of the host.

use std::{rc::Rc, time::Duration};

use super::{Role, Session};
use crate::{
    api::{self, Track},
    app::App,
    i18n::tr,
    jam::{Action, DAY_S, Message},
};

/// How long the host has to answer a pause before the music stops here anyway.
const PATIENCE: Duration = Duration::from_secs(2);
/// As many as the host lets wait.
const REQUEST_LIMIT: usize = 5;

impl App {
    /// Says why a guest can't play something else. True as a guest.
    pub(in crate::app) fn refuses_new_queue(self: &Rc<Self>) -> bool {
        let guest = self.state.borrow().is_jam_guest();
        if guest {
            self.toast(tr!("Leave the Jam to play something else"));
        }
        guest
    }

    /// Says why a guest can't change the queue or how it plays. True as a guest.
    pub(in crate::app) fn refuses_queue_edit(self: &Rc<Self>) -> bool {
        let guest = self.state.borrow().is_jam_guest();
        if guest {
            self.toast(tr!("The host controls the queue"));
        }
        guest
    }

    /// Asks the host to add `tracks`. True as a guest, whose own queue is set aside.
    pub(in crate::app) fn request_jam_songs(self: &Rc<Self>, tracks: &[Track], next: bool) -> bool {
        let refusal = {
            let state = self.state.borrow();
            let Some(jam) = &state.jam else { return false };
            let Some(guest) = jam.guest() else {
                return false;
            };
            let shareable = |t: &Track| t.seeds_radio() && api::is_video_id(&t.id);
            if !jam.connected() || tracks.is_empty() {
                None
            } else if !jam.permissions.add {
                Some(tr!("The host has turned off song requests"))
            } else if tracks.len() > REQUEST_LIMIT {
                Some(tr!("You can queue up to 5 songs at a time"))
            } else if !tracks.iter().all(shareable) {
                Some(tr!("Only songs can be added to a Jam"))
            } else {
                // Each goes right behind the song playing, so the last is sent first.
                // With none playing the first sent plays.
                let next = next && guest.entry_id.is_some();
                let ask = |track: &Track| {
                    let add = Action::Add {
                        video_id: track.id.clone(),
                        next,
                    };
                    request(jam, add);
                };
                if next {
                    tracks.iter().rev().for_each(ask);
                } else {
                    tracks.iter().for_each(ask);
                }
                None
            }
        };
        if let Some(refusal) = refusal {
            self.toast(refusal);
        }
        true
    }

    /// Asks the host to do `action`. True as a guest, whose controls all go this way.
    pub(in crate::app) fn request_jam_control(self: &Rc<Self>, action: Action) -> bool {
        let refused = {
            let state = self.state.borrow();
            let Some(jam) = &state.jam else { return false };
            let Some(guest) = jam.guest() else {
                return false;
            };
            if guest.entry_id.is_none() || !jam.connected() {
                return true;
            }
            let may = jam.permissions.control;
            if may {
                if matches!(action, Action::Next | Action::Previous | Action::Jump(_)) {
                    self.jam_work.patience.stop();
                }
                request(jam, action);
            }
            !may
        };
        if refused {
            self.toast(tr!("The host controls playback"));
        }
        true
    }

    /// Asks for the song at `row` of the shared queue.
    pub(in crate::app) fn request_jam_jump(self: &Rc<Self>, row: usize) -> bool {
        let entry = {
            let state = self.state.borrow();
            let Some(guest) = state.jam_guest() else {
                return false;
            };
            guest.queue.get(row).map(|entry| entry.entry_id)
        };
        entry.is_none_or(|entry| self.request_jam_control(Action::Jump(entry)))
    }

    pub(in crate::app) fn request_jam_seek(self: &Rc<Self>, secs: f64) -> bool {
        // A number too odd to be a place asks for the start.
        let ms = (secs.clamp(0.0, f64::from(DAY_S)) * 1_000.0).round() as u32;
        self.request_jam_control(Action::Seek(ms))
    }

    /// Notes a pause that isn't a guest's: guests mustn't start a host's sound again after
    /// an unplug, and a pause while waiting to be let in still holds once in.
    pub(in crate::app) fn note_jam_pause(&self, paused: bool, user: bool) {
        let mut state = self.state.borrow_mut();
        if !paused {
            return state.resume_jam_sound();
        }
        let Some(jam) = &mut state.jam else { return };
        match &mut jam.role {
            Role::Host(host) => host.needs_resume |= !user,
            Role::Waiting => jam.paused_here = true,
            Role::Guest(_) => {}
        }
    }

    /// Sound the user starts in a Jam plays wherever it would now, so only that device
    /// being unplugged later stops it. A guest's requests, a host's, and starts nobody
    /// asked for say nothing of it.
    pub(in crate::app) fn note_jam_output(&self) {
        let own = {
            let mut state = self.state.borrow_mut();
            let chosen =
                (state.jam.as_mut()).is_some_and(|jam| std::mem::take(&mut jam.chose_sound));
            chosen && !state.is_jam_guest() && !state.jam_guest_acting()
        };
        if own {
            self.player.watch_device(true);
        }
    }

    /// The Jam dialog's own switch, for this PC alone whatever the player's controls do.
    pub(in crate::app) fn set_jam_paused_here(self: &Rc<Self>, paused: bool) {
        self.pause_jam_guest(paused, true, true);
        self.show_jam();
    }

    /// A pause here outlasts what the host does, a new song too. With leave to control
    /// playback the user's pause goes to the host instead, unless `here`.
    pub(in crate::app) fn pause_jam_guest(self: &Rc<Self>, paused: bool, user: bool, here: bool) {
        let (asks_host, paused_here, host_plays) = {
            let state = self.state.borrow();
            let Some(jam) = &state.jam else { return };
            let Some(guest) = jam.guest() else { return };
            let asks = user && !here && jam.permissions.control && jam.connected();
            (asks, jam.paused_here, guest.host_plays())
        };
        if !paused {
            self.jam_work.patience.stop();
            if user {
                self.player.watch_device(true);
            }
        }
        if asks_host && !paused_here {
            if paused {
                self.pause_jam_unless_answered();
            }
            self.request_jam_control(if paused { Action::Pause } else { Action::Play });
            return;
        }
        if paused == paused_here {
            return;
        }
        if let Some(jam) = &mut self.state.borrow_mut().jam {
            jam.paused_here = paused;
        }
        if paused {
            // An unplug has paused the player already, but nothing shown.
            self.set_local_pause(true);
        } else {
            if user {
                self.wake_from_sleep_fade();
            }
            // Paused in both places, so one press undoes both.
            if asks_host && !host_plays {
                self.request_jam_control(Action::Play);
            }
            self.resume_jam_song();
        }
        self.show_jam();
        self.show_jam_entry();
    }

    /// Pause has to stop this PC even if the host's never answers.
    fn pause_jam_unless_answered(self: &Rc<Self>) {
        if self.jam_work.patience.running() || !self.state.borrow().jam_wants_sound() {
            return;
        }
        self.after(&self.jam_work.patience, PATIENCE, |app| {
            if app.state.borrow().jam_wants_sound() {
                app.pause_jam_guest(true, true, true);
            }
        });
    }
}

/// Names the song seen playing, so one asked for late does nothing to the next.
fn request(jam: &Session, action: Action) {
    let entry_id = jam.guest().and_then(|guest| guest.entry_id).unwrap_or(0);
    jam.send(Message::Request { entry_id, action }, None);
}
