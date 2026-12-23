//! The host's own record of who asked in, who it let in and who is here. The
//! relay only reports connections; nobody is sent anything without a yes.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use x25519_dalek::{PublicKey, StaticSecret};

use super::{
    cipher::{Cipher, random},
    clock::{Bucket, Minute},
    frame,
    invite::Invite,
    message::{Member, Message},
};

pub const GUEST_LIMIT: usize = 7;
const PENDING_LIMIT: usize = 4;
/// Knocks taken before the Jam locks itself.
const KNOCK_LIMIT: u32 = 30;
const ATTEMPT_LIMIT: u32 = 255;

struct Peer {
    member: Member,
    cipher: Cipher,
    failures: Minute,
    /// The relay's own limit, as a backlog can land here all at once.
    bucket: Bucket,
    approved: bool,
    online: bool,
}

/// A slot is one guest key's for good, even once they've gone.
struct Seat {
    key: [u8; 32],
    peer: Option<Peer>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Ignore,
    Deny,
    /// Already let in, though the relay never heard.
    Approve,
    Ask(Member),
}

/// What came from a guest.
#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    Request(Message),
    Nothing,
    /// Too many that don't open or read.
    Hostile,
}

pub struct Host {
    pub invite: Invite,
    key: StaticSecret,
    token: [u8; 32],
    seen: HashSet<[u8; 32]>,
    seats: BTreeMap<u8, Seat>,
    /// Slots the relay hasn't mentioned since we came back.
    missing: BTreeSet<u8>,
    knocks: u32,
    attempts: u32,
    locked: bool,
}

impl Default for Host {
    fn default() -> Self {
        let key = StaticSecret::from(random::<32>());
        Self {
            invite: Invite::new(PublicKey::from(&key).to_bytes()),
            key,
            token: random(),
            seen: HashSet::new(),
            seats: BTreeMap::new(),
            missing: BTreeSet::new(),
            knocks: 0,
            attempts: 0,
            locked: false,
        }
    }
}

impl Host {
    /// Opens the room, or takes it back after a lost connection.
    pub fn opening(&self) -> Vec<u8> {
        [
            [frame::OPEN_HOST].as_slice(),
            &self.invite.host_key,
            &self.token,
        ]
        .concat()
    }

    pub fn locked(&self) -> bool {
        self.locked
    }

    fn peers(&self) -> impl Iterator<Item = &Peer> {
        self.seats.values().filter_map(|seat| seat.peer.as_ref())
    }

    fn peer(&mut self, slot: u8) -> Option<&mut Peer> {
        self.seats.get_mut(&slot)?.peer.as_mut()
    }

    /// Everyone let in and connected.
    pub fn recipients(&self) -> Vec<u8> {
        self.peers()
            .filter(|peer| peer.approved && peer.online)
            .map(|peer| peer.member.slot)
            .collect()
    }

    /// Seals for `slot`, only while they're let in and connected.
    pub fn recipient(&self, slot: u8) -> Option<&Cipher> {
        let peer = self.seats.get(&slot)?.peer.as_ref()?;
        (peer.approved && peer.online).then_some(&peer.cipher)
    }

    pub fn pending(&self) -> Vec<u8> {
        self.peers()
            .filter(|peer| !peer.approved)
            .map(|peer| peer.member.slot)
            .collect()
    }

    /// Back on the relay, which now goes through who is still there.
    pub fn begin_replay(&mut self) {
        self.missing = self.peers().map(|peer| peer.member.slot).collect();
    }

    pub fn missing(&self) -> &BTreeSet<u8> {
        &self.missing
    }

    pub fn knock(&mut self, slot: u8, key: &[u8; 32], sealed: &[u8]) -> Decision {
        if let Some(seat) = self.seats.get(&slot)
            && seat.key == *key
            && let Some(peer) = &seat.peer
            && !peer.online
        {
            self.missing.remove(&slot);
            return if peer.approved {
                Decision::Approve
            } else {
                Decision::Ignore
            };
        }
        if self.attempts == ATTEMPT_LIMIT {
            self.locked = true;
            return Decision::Ignore;
        }
        self.attempts += 1;
        if !self.seen.insert(*key) || self.seats.contains_key(&slot) {
            return Decision::Deny;
        }
        if self.locked || self.knocks >= KNOCK_LIMIT || self.pending().len() >= PENDING_LIMIT {
            return Decision::Ignore;
        }
        self.knocks += 1;
        self.locked = self.knocks == KNOCK_LIMIT;
        let peer = self.admit(slot, key, sealed);
        let decision = peer
            .as_ref()
            .map_or(Decision::Deny, |peer| Decision::Ask(peer.member.clone()));
        self.seats.insert(slot, Seat { key: *key, peer });
        decision
    }

    /// None for a knock that doesn't open with this Jam's invite.
    fn admit(&self, slot: u8, key: &[u8; 32], sealed: &[u8]) -> Option<Peer> {
        let mut cipher = Cipher::new(&self.invite, &self.key, Some(key))?;
        let Message::Knock { name } = Message::decode(&cipher.open(sealed)?)? else {
            return None;
        };
        Some(Peer {
            member: Member::new(slot, &name),
            cipher,
            failures: Minute::new(2),
            bucket: Bucket::new(10, 2_000),
            approved: false,
            online: false,
        })
    }

    pub fn lock(&mut self, on: bool) {
        if self.locked && !on {
            self.knocks = 0;
        }
        self.locked = on;
    }

    pub fn approve(&mut self, slot: u8) -> bool {
        let full = self.peers().filter(|peer| peer.approved).count() >= GUEST_LIMIT;
        match self.peer(slot) {
            Some(peer) if !peer.approved && !full => {
                peer.approved = true;
                true
            }
            _ => false,
        }
    }

    pub fn joined(&mut self, slot: u8, key: &[u8; 32]) -> Option<Member> {
        let seat = self.seats.get_mut(&slot).filter(|seat| seat.key == *key)?;
        let peer = seat.peer.as_mut()?;
        if !peer.approved || peer.online {
            return None;
        }
        peer.online = true;
        self.missing.remove(&slot);
        Some(peer.member.clone())
    }

    pub fn away(&mut self, slot: u8) -> bool {
        match self.peer(slot) {
            Some(peer) if peer.approved => {
                peer.online = false;
                self.missing.remove(&slot);
                true
            }
            _ => false,
        }
    }

    pub fn remove(&mut self, slot: u8) -> bool {
        self.missing.remove(&slot);
        self.seats
            .get_mut(&slot)
            .is_some_and(|seat| seat.peer.take().is_some())
    }

    pub fn request(&mut self, slot: u8, sealed: &[u8], now: i64) -> Received {
        let Some(peer) = self.peer(slot).filter(|peer| peer.approved && peer.online) else {
            return Received::Nothing;
        };
        if !peer.bucket.take(now) {
            return Received::Nothing;
        }
        let message = peer.cipher.open(sealed);
        match message.and_then(|bytes| Message::decode(&bytes)) {
            Some(message @ Message::Request { .. }) => Received::Request(message),
            _ if peer.failures.accept(now) => Received::Nothing,
            _ => Received::Hostile,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jam::{
        cipher::Sequence,
        message::{Action, State},
        outbox::{Outbox, Step},
    };

    struct Caller {
        key: [u8; 32],
        cipher: Cipher,
        sequence: Sequence,
        knock: Vec<u8>,
    }

    fn caller(invite: &Invite) -> Caller {
        let own = StaticSecret::from(random::<32>());
        let cipher = Cipher::new(invite, &own, None).unwrap();
        let mut sequence = connected();
        let name = Message::Knock {
            name: "Listener".into(),
        };
        let knock = cipher
            .seal(&[], &name.encode().unwrap(), &mut sequence)
            .unwrap();
        Caller {
            key: PublicKey::from(&own).to_bytes(),
            cipher,
            sequence,
            knock,
        }
    }

    fn connected() -> Sequence {
        let mut sequence = Sequence::default();
        sequence.reconnect().unwrap();
        sequence
    }

    fn ask(slot: u8) -> Decision {
        Decision::Ask(Member::new(slot, "Listener"))
    }

    #[test]
    fn only_the_key_let_in_is_ever_sent_to() {
        let mut host = Host::default();
        let (first, other) = (caller(&host.invite), caller(&host.invite));
        assert_eq!(host.knock(1, &first.key, &first.knock), ask(1));
        assert_eq!(host.knock(1, &first.key, &first.knock), Decision::Ignore);
        assert_eq!(host.joined(1, &first.key), None, "never let in");
        assert!(host.recipient(1).is_none());
        assert!(host.approve(1));
        assert!(!host.approve(1));
        assert_eq!(host.knock(1, &first.key, &first.knock), Decision::Approve);
        assert_eq!(host.joined(1, &other.key), None);
        assert!(host.recipient(1).is_none());
        assert!(host.joined(1, &first.key).is_some());
        assert!(host.recipient(1).is_some());
        assert_eq!(host.knock(2, &first.key, &first.knock), Decision::Deny);
        assert!(host.remove(1));
        assert_eq!(host.joined(1, &first.key), None);
        assert!(host.recipient(1).is_none());
        assert_eq!(host.knock(1, &first.key, &first.knock), Decision::Deny);
        assert_eq!(host.knock(3, &other.key, &other.knock), ask(3));
        assert!(host.remove(3));
        assert_eq!(host.knock(4, &other.key, &other.knock), Decision::Deny);
        let stranger = caller(&Host::default().invite);
        assert_eq!(
            host.knock(5, &stranger.key, &stranger.knock),
            Decision::Deny
        );
    }

    #[test]
    fn knocks_run_out_and_lock_the_room() {
        let mut host = Host::default();
        for slot in 1..=31 {
            let caller = caller(&host.invite);
            let decision = host.knock(slot, &caller.key, &caller.knock);
            if slot == 5 {
                assert_eq!(decision, Decision::Ignore, "four wait already");
                (1..=4).for_each(|slot| assert!(host.remove(slot)));
            } else {
                assert_eq!(decision, ask(slot));
                if slot > 5 {
                    host.remove(slot);
                }
            }
        }
        assert!(host.locked());
        let refused = caller(&host.invite);
        assert_eq!(
            host.knock(32, &refused.key, &refused.knock),
            Decision::Ignore
        );
        host.lock(false);
        let allowed = caller(&host.invite);
        assert_eq!(host.knock(33, &allowed.key, &allowed.knock), ask(33));
        for _ in 34..=255 {
            host.knock(1, &refused.key, &refused.knock);
        }
        for _ in 0..2 {
            assert_eq!(
                host.knock(1, &refused.key, &refused.knock),
                Decision::Ignore
            );
            assert!(host.locked());
            host.lock(false);
        }
    }

    #[test]
    fn a_backlog_of_requests_is_dropped_past_the_relays_limit() {
        let mut host = Host::default();
        let mut guest = caller(&host.invite);
        host.knock(1, &guest.key, &guest.knock);
        host.approve(1);
        host.joined(1, &guest.key);
        let request = Message::Request {
            entry_id: 1,
            action: Action::Next,
        };
        let plain = request.encode().unwrap();
        let mut passes = |now| {
            let sealed = guest.cipher.seal(&[], &plain, &mut guest.sequence);
            host.request(1, &sealed.unwrap(), now) == Received::Request(request.clone())
        };
        assert!((0..10).all(|_| passes(0)));
        assert!((0..200).all(|_| !passes(0)));
        assert!(passes(2_000));
        assert!(!passes(2_000));
    }

    #[test]
    fn seven_guests_fit_and_only_the_newest_waits_for_the_relay() {
        let mut host = Host::default();
        for slot in 1..=8 {
            let caller = caller(&host.invite);
            assert_eq!(host.knock(slot, &caller.key, &caller.knock), ask(slot));
            assert_eq!(host.approve(slot), slot < 8);
            host.joined(slot, &caller.key);
        }
        let recipients = host.recipients();
        assert_eq!(recipients.len(), 7);
        let mut outbox = Outbox::default();
        let mut sequence = connected();
        let state = |rev, entry_id| {
            Message::State(State {
                queue_rev: rev,
                entry_id,
                position_ms: 0,
                at_relay_ms: 500,
                playing: true,
            })
        };
        let mut nonces = HashSet::new();
        for entry in 0..10 {
            outbox.publish(&state(1, entry), &recipients).unwrap();
            for _ in &recipients {
                let Some(Step::Send(frame)) = outbox.next(Some(&host), &mut sequence, 0) else {
                    panic!("a burst of ten songs should fit");
                };
                nonces.insert(frame[2..14].to_vec());
            }
        }
        assert_eq!(nonces.len(), 70);
        // Ten frames short of the relay's 120.
        for _ in 0..40 {
            assert!(outbox.enqueue(vec![frame::DENY, 8]));
            let step = outbox.next(Some(&host), &mut sequence, 0);
            assert!(matches!(step, Some(Step::Send(_))));
        }
        for rev in 1..=10 {
            let queue = Message::Queue {
                rev,
                entries: Vec::new(),
            };
            outbox.publish(&queue, &[1]).unwrap();
            outbox.publish(&state(rev, rev), &[1]).unwrap();
        }
        let mut next = |now| outbox.next(Some(&host), &mut sequence, now);
        assert!(matches!(next(0), Some(Step::Wait)));
        assert!(matches!(next(500), Some(Step::Send(_))), "the last queue");
        assert!(matches!(next(1_000), Some(Step::Send(_))), "its state");
        assert!(matches!(next(1_500), Some(Step::Idle)));
    }
}
