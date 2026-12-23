//! One Jam from joining to leaving: what each frame, command and timer does.
//! Every step takes the time it runs at, so a deadline that passed while the
//! PC slept ends the Jam before anything else is heard.

use std::{
    collections::HashSet,
    future::poll_fn,
    pin::pin,
    sync::{Arc, atomic::AtomicI64},
    task::{Context, Poll},
    time::Duration,
};

use tokio::sync::mpsc;
use x25519_dalek::{PublicKey, StaticSecret};

use super::{
    cipher::{Cipher, Sequence, random},
    clock::{self, Bucket, Clock, Minute},
    frame::{self, Close, Frame},
    host::{Decision, Host, Received},
    invite::Invite,
    message::{Action, Member, Message, Refusal, State},
    outbox::{Outbox, Step},
    socket::{Incoming, Transport},
};
use crate::platform::network::Online;

/// Events the UI may fall behind by before the Jam ends.
pub const EVENT_BUFFER: usize = 128;
/// Clock measurements taken in a row.
const PROBES: u8 = 4;
const PING_EVERY: i64 = 50_000;

/// What the app asks of a Jam. The first four are the host's alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Approve(u8),
    Deny(u8),
    Remove(u8),
    /// Turns new guests away, and whoever waits now.
    Lock(bool),
    /// From the host, to one guest or all of them; from a guest, to the host.
    /// One past the protocol's limits ends the Jam.
    Send(Message, Option<u8>),
}

/// What happened in a Jam. Slots are guests', and 0 the host's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The room is open, or taken back after `Reconnecting`.
    Hosting(Invite),
    /// The host was asked and hasn't answered.
    Waiting,
    /// Let in and heard from the host.
    Connected,
    Reconnecting,
    Knock(Member),
    Joined(Member),
    Away(u8),
    Left(u8),
    Locked(bool),
    HostAway,
    HostBack,
    Message(Message, u8),
    Closed(Close),
}

pub type Connect = Box<dyn FnMut([u8; 16]) -> Box<dyn Transport> + Send>;

pub enum Role {
    Host(Box<Host>),
    Guest(Box<Guest>),
}

pub struct Guest {
    invite: Invite,
    name: String,
    cipher: Option<Cipher>,
    /// Takes this guest's place back after a lost connection.
    token: Option<[u8; 16]>,
    slot: Option<u8>,
    /// Whether the host itself was heard on this connection, not just the relay.
    authenticated: bool,
    host_away: bool,
    recovery: Option<Recovery>,
    /// One under the relay's ten, saving the last frame for leaving.
    budget: Bucket,
    inbound: Minute,
    failures: Minute,
}

impl Guest {
    pub fn new(invite: Invite, name: String) -> Self {
        Self {
            invite,
            name,
            cipher: None,
            token: None,
            slot: None,
            authenticated: false,
            host_away: false,
            recovery: None,
            budget: Bucket::new(9, 2_000),
            inbound: Minute::new(600),
            failures: Minute::new(2),
        }
    }

    /// Under a new key each time, as the last one may have reached the host.
    fn knock(&mut self, sequence: &mut Sequence) -> Option<Vec<u8>> {
        let own = StaticSecret::from(random::<32>());
        let cipher = Cipher::new(&self.invite, &own, None)?;
        let name = Message::Knock {
            name: self.name.clone(),
        };
        let head = [[frame::KNOCK].as_slice(), PublicKey::from(&own).as_bytes()].concat();
        let knock = cipher.seal(&head, &name.encode()?, sequence)?;
        self.cipher = Some(cipher);
        Some(knock)
    }
}

/// The relay says who is connected; only the host's own view of the room,
/// whole and matching, brings a guest back into it.
struct Recovery {
    returning_host: bool,
    roster: Option<Message>,
    queue: Option<Message>,
    state: Option<State>,
}

impl Recovery {
    fn new(returning_host: bool) -> Self {
        Self {
            returning_host,
            roster: None,
            queue: None,
            state: None,
        }
    }

    /// The roster, queue and state once all three are in and agree.
    fn accept(&mut self, message: Message, relay_now: i64) -> Option<[Message; 3]> {
        match message {
            Message::Roster { .. } => self.roster = Some(message),
            Message::Queue { .. } => {
                self.queue = Some(message);
                self.state = None;
            }
            Message::State(state) => self.state = Some(state),
            _ => return None,
        }
        let state = self.state?;
        let Some(Message::Queue { rev, entries }) = &self.queue else {
            return None;
        };
        let playing = if entries.is_empty() {
            state.entry_id == 0 && !state.playing
        } else {
            entries.iter().any(|entry| entry.entry_id == state.entry_id)
        };
        if !playing || state.queue_rev != *rev || state.target(relay_now, 0.0).is_none() {
            return None;
        }
        // The queue stays if the roster is still to come.
        let roster = self.roster.take()?;
        Some([roster, self.queue.take()?, Message::State(state)])
    }
}

/// Each due at most once at a time.
#[derive(Clone, Copy)]
enum Timer {
    /// These four end the Jam.
    Lifetime,
    Timeout,
    Approval,
    Resume,
    Reconnect,
    /// The rest go with the connection.
    Open,
    Ping,
    Sample,
    Resync,
    Write,
}

const TIMERS: usize = Timer::Write as usize + 1;

pub struct Session {
    role: Role,
    connect: Connect,
    /// None once the Jam is over.
    events: Option<mpsc::Sender<Event>>,
    socket: Option<Box<dyn Transport>>,
    timers: [Option<i64>; TIMERS],
    clock: Clock,
    sequence: Sequence,
    outbox: Outbox,
    /// Guests removed whom the relay hasn't yet said left.
    removals: HashSet<u8>,
    sending: bool,
    awaiting_pong: bool,
    /// The relay has let this connection in.
    welcomed: bool,
    /// Some connection got as far as the relay's answer.
    established: bool,
    attempts: u32,
    samples: Vec<i64>,
    probes: u8,
    time_budget: Bucket,
    inbound: Minute,
}

impl Session {
    pub fn new(
        role: Role,
        connect: Connect,
        events: mpsc::Sender<Event>,
        offset: Arc<AtomicI64>,
    ) -> Self {
        Self {
            role,
            connect,
            events: Some(events),
            socket: None,
            timers: [None; TIMERS],
            clock: Clock::new(offset),
            sequence: Sequence::default(),
            outbox: Outbox::default(),
            removals: HashSet::new(),
            sending: false,
            awaiting_pong: false,
            welcomed: false,
            established: false,
            attempts: 0,
            samples: Vec::new(),
            probes: 0,
            // One under the relay's 12, as a probe that travels faster than
            // the last would end the Jam.
            time_budget: Bucket::new(11, 15_000),
            inbound: Minute::new(1_200),
        }
    }

    pub async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let mut network = pin!(network_back());
        self.start(clock::ticks());
        while self.events.is_some() {
            // `Lifetime` is always set.
            let next = self.timers.iter().flatten().min().copied().unwrap_or(0);
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.command(command, clock::ticks()),
                    None => return self.end().await,
                },
                incoming = poll_fn(|cx| self.poll(cx)) => self.incoming(incoming, clock::ticks()),
                () = tokio::time::sleep_until(clock::instant(next).into()) => {
                    self.tick(clock::ticks());
                }
                () = &mut network => {
                    network.set(network_back());
                    self.network_back(clock::ticks());
                }
            }
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Incoming> {
        match &mut self.socket {
            Some(socket) => socket.poll(cx),
            None => Poll::Pending,
        }
    }

    fn start(&mut self, now: i64) {
        self.deadline(Timer::Lifetime, now + 43_200_000);
        self.deadline(Timer::Timeout, now + 20_000);
        self.open(now);
    }

    /// Tells the relay on the way out, waiting a second at most.
    async fn end(mut self) {
        let socket = self.socket.take().filter(|_| self.welcomed);
        let sending = self.sending;
        let command = match self.role {
            Role::Host(_) => frame::END,
            Role::Guest(_) => frame::LEAVE,
        };
        self.finish(Close::Ended);
        let Some(mut socket) = socket else {
            return;
        };
        let leaving = async {
            while sending
                && let Incoming::Frame(_) | Incoming::Pong = poll_fn(|cx| socket.poll(cx)).await
            {
            }
            socket.send(vec![command]);
            // The relay closes its end once it has dealt with this.
            while !matches!(
                poll_fn(|cx| socket.poll(cx)).await,
                Incoming::Broken | Incoming::Malformed
            ) {}
        };
        // Late either way, the relay notices the closed socket instead.
        let _ = tokio::time::timeout(Duration::from_secs(1), leaving).await;
    }

    fn finish(&mut self, reason: Close) {
        let Some(events) = self.events.take() else {
            return;
        };
        self.disconnect();
        self.timers = [None; TIMERS];
        let _ = events.try_send(Event::Closed(reason));
    }

    fn emit(&mut self, event: Event) {
        if let Some(events) = &self.events
            && events.try_send(event).is_err()
        {
            self.finish(Close::Flooding);
        }
    }

    fn set(&mut self, timer: Timer, at: i64) {
        self.timers[timer as usize] = Some(at);
    }

    fn clear(&mut self, timer: Timer) {
        self.timers[timer as usize] = None;
    }

    fn is_set(&self, timer: Timer) -> bool {
        self.timers[timer as usize].is_some()
    }

    /// Set unless it's running already.
    fn deadline(&mut self, timer: Timer, at: i64) {
        self.timers[timer as usize].get_or_insert(at);
    }

    fn take_due(&mut self, timer: Timer, now: i64) -> bool {
        self.timers[timer as usize]
            .take_if(|at| *at <= now)
            .is_some()
    }

    /// Ends the Jam past a deadline; true once it's over.
    fn expired(&mut self, now: i64) -> bool {
        let timeout = if self.established {
            Close::HostGone
        } else {
            Close::Unavailable
        };
        let first = [
            (Timer::Lifetime, Close::Expired),
            (Timer::Timeout, timeout),
            (Timer::Approval, Close::Denied),
            (Timer::Resume, Close::HostGone),
        ]
        .into_iter()
        .filter_map(|(timer, reason)| Some((self.timers[timer as usize]?, reason)))
        .min_by_key(|(at, _)| *at);
        if let Some((at, reason)) = first
            && now >= at
        {
            self.finish(reason);
        }
        self.events.is_none()
    }

    fn tick(&mut self, now: i64) {
        if self.expired(now) {
            return;
        }
        if self.take_due(Timer::Open, now) {
            self.dropped(now);
        }
        if self.take_due(Timer::Reconnect, now) {
            self.open(now);
        }
        if self.take_due(Timer::Ping, now) {
            self.keep_alive(now);
        }
        if self.take_due(Timer::Sample, now) {
            self.probe(now);
        }
        if self.take_due(Timer::Resync, now) {
            self.resync(now);
        }
        if self.take_due(Timer::Write, now) {
            self.write(now);
        }
    }

    /// The old connection died with the network, however alive it looks.
    fn network_back(&mut self, now: i64) {
        if self.expired(now) {
            return;
        }
        if self.is_set(Timer::Reconnect) {
            self.open(now);
        } else if self.established {
            self.dropped(now);
        }
    }

    fn open(&mut self, now: i64) {
        self.clear(Timer::Reconnect);
        let Some((room, hello)) = self.hello() else {
            return self.finish(Close::Unavailable);
        };
        self.socket = Some((self.connect)(room));
        self.set(Timer::Open, now + 15_000);
        self.set(Timer::Ping, now + PING_EVERY);
        self.enqueue(hello, now);
    }

    /// The room to connect to and the first frame to send it.
    fn hello(&mut self) -> Option<([u8; 16], Vec<u8>)> {
        self.sequence.reconnect()?;
        Some(match &mut self.role {
            Role::Host(host) => (host.invite.room(), host.opening()),
            Role::Guest(guest) => {
                let hello = match &guest.token {
                    Some(token) => [[frame::RESUME].as_slice(), token].concat(),
                    None => guest.knock(&mut self.sequence)?,
                };
                (guest.invite.room(), hello)
            }
        })
    }

    fn keep_alive(&mut self, now: i64) {
        // The last ping had a whole interval to be answered.
        if self.awaiting_pong {
            return self.dropped(now);
        }
        if let Some(socket) = &mut self.socket {
            socket.ping();
            self.awaiting_pong = true;
            self.set(Timer::Ping, now + PING_EVERY);
        }
    }

    /// The relay answered this connection.
    fn ready(&mut self) {
        self.clear(Timer::Open);
        if !self.established {
            self.clear(Timer::Timeout);
        }
        self.established = true;
    }

    fn await_connection(&mut self, now: i64) {
        self.deadline(Timer::Timeout, now + 300_000);
    }

    fn confirmed(&mut self) {
        self.clear(Timer::Timeout);
        self.clear(Timer::Resync);
        self.attempts = 0;
    }

    fn disconnect(&mut self) {
        for timer in [
            Timer::Open,
            Timer::Ping,
            Timer::Sample,
            Timer::Resync,
            Timer::Write,
        ] {
            self.clear(timer);
        }
        self.socket = None;
        self.sending = false;
        self.awaiting_pong = false;
        self.welcomed = false;
        self.outbox.clear();
        match &mut self.role {
            Role::Host(host) => {
                for slot in host.recipients() {
                    self.away(slot);
                }
            }
            Role::Guest(guest) => {
                guest.authenticated = false;
                guest.host_away = false;
                guest.recovery = None;
            }
        }
    }

    fn dropped(&mut self, now: i64) {
        let waiting = self.is_set(Timer::Timeout) || self.is_set(Timer::Resume);
        let notify = self.welcomed || !waiting;
        self.disconnect();
        if !self.established {
            return self.finish(Close::Unavailable);
        }
        if self.can_return_as_guest() {
            // The relay keeps a guest's place this long.
            self.clear(Timer::Timeout);
            self.deadline(Timer::Resume, now + 3_600_000);
        } else {
            self.await_connection(now);
        }
        if notify {
            self.emit(Event::Reconnecting);
        }
        if self.events.is_some() {
            let wait = (1_i64 << self.attempts.min(4)).min(15) * 1_000;
            // Not all at once after the relay restarts.
            let spread = i64::from(u16::from_ne_bytes(random())) % 401;
            self.attempts = self.attempts.saturating_add(1);
            self.set(Timer::Reconnect, now + wait + spread);
        }
    }

    /// Whether this is a guest the host let in, whose place the relay holds.
    fn can_return_as_guest(&self) -> bool {
        matches!(&self.role, Role::Guest(guest) if guest.token.is_some())
    }

    fn enqueue(&mut self, frame: Vec<u8>, now: i64) {
        if self.socket.is_none() {
            return;
        }
        if !self.outbox.enqueue(frame) {
            return self.finish(Close::Flooding);
        }
        self.write(now);
    }

    fn write(&mut self, now: i64) {
        if self.sending || self.is_set(Timer::Write) {
            return;
        }
        let Some(socket) = &mut self.socket else {
            return;
        };
        let host = match &self.role {
            Role::Host(host) => Some(host.as_ref()),
            Role::Guest(_) => None,
        };
        match self.outbox.next(host, &mut self.sequence, now) {
            Some(Step::Send(frame)) => {
                socket.send(frame);
                self.sending = true;
            }
            Some(Step::Wait) => self.set(Timer::Write, now + 500),
            Some(Step::Idle) => {}
            None => self.finish(Close::Unavailable),
        }
    }

    fn command(&mut self, command: Command, now: i64) {
        if self.expired(now) {
            return;
        }
        let (message, to) = match command {
            Command::Send(message, to) => (message, to),
            command => return self.manage(&command, now),
        };
        if !self.welcomed {
            return;
        }
        match &mut self.role {
            Role::Host(host) if message.is_hosts() => {
                let mut slots = host.recipients();
                slots.retain(|slot| to.is_none_or(|to| to == *slot));
                if slots.is_empty() {
                    return;
                }
                match self.outbox.publish(&message, &slots) {
                    Some(()) => self.write(now),
                    None => self.finish(Close::Unavailable),
                }
            }
            Role::Guest(_) => self.request(&message, now),
            Role::Host(_) => {}
        }
    }

    /// The host's own commands. One missed for want of a connection goes when
    /// the relay next mentions the guest.
    fn manage(&mut self, command: &Command, now: i64) {
        let Role::Host(host) = &mut self.role else {
            return;
        };
        let frame = match *command {
            Command::Approve(slot) => {
                if !host.approve(slot) {
                    return;
                }
                vec![frame::APPROVE, slot]
            }
            Command::Deny(slot) => {
                if !host.pending().contains(&slot) {
                    return;
                }
                self.left(slot);
                vec![frame::DENY, slot]
            }
            Command::Remove(slot) => return self.remove(slot, now),
            Command::Lock(on) => {
                host.lock(on);
                if on {
                    for slot in host.pending() {
                        self.left(slot);
                    }
                }
                self.emit(Event::Locked(on));
                vec![frame::LOCK, u8::from(on)]
            }
            Command::Send(..) => return,
        };
        if self.welcomed {
            self.enqueue(frame, now);
        }
    }

    fn remove(&mut self, slot: u8, now: i64) {
        if self.left(slot) {
            self.removals.insert(slot);
            if self.welcomed {
                self.enqueue(vec![frame::KICK, slot], now);
            }
        }
    }

    /// True if they were here or waiting.
    fn left(&mut self, slot: u8) -> bool {
        let Role::Host(host) = &mut self.role else {
            return false;
        };
        let known = host.remove(slot);
        if known {
            self.outbox.discard(slot);
            self.emit(Event::Left(slot));
        }
        known
    }

    fn away(&mut self, slot: u8) {
        if let Role::Host(host) = &mut self.role
            && host.away(slot)
        {
            self.outbox.discard(slot);
            self.emit(Event::Away(slot));
        }
    }

    /// A guest's message to the host.
    fn request(&mut self, message: &Message, now: i64) {
        let Role::Guest(guest) = &mut self.role else {
            return;
        };
        let Message::Request { action, .. } = message else {
            return;
        };
        let resync = *action == Action::Resync;
        if guest.host_away || !(guest.authenticated || resync) {
            return;
        }
        if !guest.budget.take(now) {
            // One of our own goes again by itself.
            if !(resync && guest.recovery.is_some()) {
                self.emit(Event::Message(Message::Refused(Refusal::Limit), 0));
            }
            return;
        }
        let plain = message.encode();
        let sealed = guest
            .cipher
            .as_ref()
            .zip(plain)
            .and_then(|(cipher, plain)| cipher.seal(&[frame::TO_HOST], &plain, &mut self.sequence));
        match sealed {
            Some(sealed) => self.enqueue(sealed, now),
            None => self.finish(Close::Unavailable),
        }
    }

    fn incoming(&mut self, incoming: Incoming, now: i64) {
        if self.expired(now) {
            return;
        }
        match incoming {
            Incoming::Sent => {
                self.sending = false;
                self.write(now);
            }
            Incoming::Frame(bytes) => self.receive(&bytes, now),
            Incoming::Pong => self.awaiting_pong = false,
            Incoming::Broken => self.dropped(now),
            Incoming::Malformed => self.finish(Close::Unavailable),
        }
    }

    fn receive(&mut self, bytes: &[u8], now: i64) {
        if !self.inbound.accept(now) {
            return self.finish(Close::Flooding);
        }
        let Some(frame) = Frame::parse(bytes) else {
            return self.finish(Close::Unavailable);
        };
        let hosting = matches!(self.role, Role::Host(_));
        let returning = self.can_return_as_guest();
        match frame {
            // A busy relay turns away even those whose place it still holds.
            Frame::Closed(Close::Full | Close::Flooding)
                if !self.welcomed && self.established && (hosting || returning) =>
            {
                self.dropped(now);
            }
            // The relay gave their place up, which isn't the host's refusal.
            Frame::Closed(Close::Denied) if returning => self.finish(Close::Expired),
            Frame::Closed(reason) => self.finish(reason),
            Frame::Wait if !self.welcomed && !hosting && !returning => {
                if !self.is_set(Timer::Open) {
                    return self.finish(Close::Unavailable);
                }
                self.ready();
                self.deadline(Timer::Approval, now + 120_000);
                self.emit(Event::Waiting);
            }
            Frame::Welcome {
                slot,
                relay,
                token,
                flags,
            } if !self.welcomed && hosting == (slot == 0) => {
                self.welcome(slot, relay, token, flags, now);
            }
            Frame::Time { sent, relay } if self.welcomed => {
                let Some(at) = self.samples.iter().position(|sample| *sample == sent) else {
                    return;
                };
                self.samples.swap_remove(at);
                self.clock.sample(sent, now, relay);
                // The first answer follows the whole replay, so whoever it
                // left out is gone.
                if let Role::Host(host) = &self.role {
                    for slot in host.missing().clone() {
                        self.left(slot);
                    }
                }
            }
            _ if !self.welcomed => self.finish(Close::Unavailable),
            frame if hosting => self.host_frame(&frame, now),
            frame => self.guest_frame(&frame, now),
        }
    }

    fn welcome(&mut self, slot: u8, relay: i64, token: [u8; 16], flags: u8, now: i64) {
        let returning = self.established;
        let relay_locked = flags & frame::LOCKED != 0;
        match &mut self.role {
            Role::Host(host) => {
                if returning {
                    // A new room has none of our guests in it.
                    if flags & frame::CREATED != 0 {
                        return self.finish(Close::HostGone);
                    }
                    host.begin_replay();
                }
                let missed_lock = host.locked() && !relay_locked;
                if relay_locked {
                    host.lock(true);
                }
                let (invite, locked) = (host.invite.clone(), host.locked());
                self.enter(relay, now);
                self.confirmed();
                self.emit(Event::Hosting(invite));
                if missed_lock {
                    self.enqueue(vec![frame::LOCK, 1], now);
                }
                self.emit(Event::Locked(locked));
            }
            Role::Guest(guest) => {
                if guest.slot.is_some_and(|previous| previous != slot) {
                    return self.finish(Close::Unavailable);
                }
                let resuming = guest.token.replace(token).is_some();
                guest.slot = Some(slot);
                self.enter(relay, now);
                self.clear(Timer::Approval);
                self.clear(Timer::Resume);
                self.await_connection(now);
                if flags & frame::HOST_PRESENT == 0 {
                    self.wait_for_host(now);
                } else if resuming {
                    self.resync(now);
                }
            }
        }
        if self.welcomed {
            self.sample_clock(now);
        }
    }

    fn enter(&mut self, relay: i64, now: i64) {
        self.ready();
        self.welcomed = true;
        self.clock.reset(Some(relay), now);
    }

    fn host_frame(&mut self, frame: &Frame, now: i64) {
        let Role::Host(host) = &mut self.role else {
            return;
        };
        match *frame {
            Frame::Knocked { slot, key, sealed } => {
                let was_locked = host.locked();
                let decision = host.knock(slot, key, sealed);
                let locked = host.locked() && !was_locked;
                match decision {
                    Decision::Ask(member) => self.emit(Event::Knock(member)),
                    Decision::Deny => self.enqueue(vec![frame::DENY, slot], now),
                    Decision::Approve => self.enqueue(vec![frame::APPROVE, slot], now),
                    Decision::Ignore => {}
                }
                if locked {
                    self.emit(Event::Locked(true));
                }
            }
            Frame::Joined { slot, .. } | Frame::Away(slot) if self.removals.contains(&slot) => {
                self.enqueue(vec![frame::KICK, slot], now);
            }
            Frame::Joined { slot, key } => {
                if let Some(member) = host.joined(slot, key) {
                    self.emit(Event::Joined(member));
                }
            }
            Frame::Away(slot) => self.away(slot),
            Frame::Left(slot) => {
                self.removals.remove(&slot);
                self.left(slot);
            }
            Frame::Locked => {
                host.lock(true);
                self.emit(Event::Locked(true));
            }
            Frame::From { slot, sealed } => match host.request(slot, sealed, now) {
                Received::Request(message) => self.emit(Event::Message(message, slot)),
                Received::Nothing => {}
                Received::Hostile => self.remove(slot, now),
            },
            _ => self.finish(Close::Unavailable),
        }
    }

    fn guest_frame(&mut self, frame: &Frame, now: i64) {
        let Role::Guest(guest) = &mut self.role else {
            return;
        };
        match *frame {
            Frame::HostAway => self.wait_for_host(now),
            Frame::HostBack => {
                // The host's new connection can beat news of the old one closing.
                if guest.recovery.is_none() {
                    self.wait_for_host(now);
                }
                if matches!(&self.role, Role::Guest(guest) if guest.host_away) {
                    self.resync(now);
                }
            }
            Frame::FromHost(sealed) => self.read_host(sealed, now),
            _ => self.finish(Close::Unavailable),
        }
    }

    fn read_host(&mut self, sealed: &[u8], now: i64) {
        let Role::Guest(guest) = &mut self.role else {
            return;
        };
        if !guest.inbound.accept(now) {
            return self.finish(Close::Flooding);
        }
        if guest.host_away {
            return;
        }
        let plain = guest.cipher.as_mut().and_then(|cipher| cipher.open(sealed));
        let message = plain.and_then(|plain| Message::decode(&plain));
        let Some(message) = message.filter(Message::is_hosts) else {
            if !guest.failures.accept(now) {
                self.finish(Close::Unavailable);
            }
            return;
        };
        if let Message::Roster { recipient, .. } = &message
            && guest.slot != Some(*recipient)
        {
            return self.finish(Close::Unavailable);
        }
        if let Some(recovery) = &mut guest.recovery {
            let relay_now = self.clock.relay_time(now).unwrap_or(0);
            let Some(snapshot) = recovery.accept(message, relay_now) else {
                return;
            };
            let back = if recovery.returning_host {
                Event::HostBack
            } else {
                Event::Connected
            };
            guest.recovery = None;
            guest.authenticated = true;
            self.confirmed();
            self.emit(back);
            for message in snapshot {
                self.emit(Event::Message(message, 0));
            }
            return;
        }
        if !std::mem::replace(&mut guest.authenticated, true) {
            self.confirmed();
            self.emit(Event::Connected);
        }
        self.emit(Event::Message(message, 0));
    }

    fn wait_for_host(&mut self, now: i64) {
        let Role::Guest(guest) = &mut self.role else {
            return;
        };
        if guest.host_away {
            return;
        }
        let returning = guest.authenticated
            || guest
                .recovery
                .as_ref()
                .is_some_and(|recovery| recovery.returning_host);
        if let Some(cipher) = &mut guest.cipher {
            cipher.host_went_away();
        }
        guest.recovery = Some(Recovery::new(returning));
        guest.authenticated = false;
        guest.host_away = true;
        self.clear(Timer::Resync);
        self.outbox.clear();
        self.await_connection(now);
        self.emit(Event::HostAway);
    }

    /// Asks the host for everything again, until it all comes.
    fn resync(&mut self, now: i64) {
        let Role::Guest(guest) = &mut self.role else {
            return;
        };
        guest.recovery.get_or_insert_with(|| Recovery::new(false));
        guest.host_away = false;
        // It may be over a limit here or at the host, and nothing else would ask again.
        self.deadline(Timer::Resync, now + 5_000);
        let request = Message::Request {
            entry_id: 0,
            action: Action::Resync,
        };
        self.request(&request, now);
    }

    fn sample_clock(&mut self, now: i64) {
        self.samples.clear();
        self.clock.reset(None, now);
        self.probes = PROBES;
        self.probe(now);
    }

    fn probe(&mut self, now: i64) {
        if !self.time_budget.take(now) {
            // A flurry of reconnects can use the whole budget, and a returning
            // host needs one answer to know who left.
            let missing = matches!(&self.role, Role::Host(host) if !host.missing().is_empty());
            if self.probes == PROBES && missing {
                self.probes = 1;
                self.set(Timer::Sample, now + 15_000);
            }
            return;
        }
        self.probes -= 1;
        if self.probes > 0 {
            self.set(Timer::Sample, now + 200);
        }
        self.samples.push(now);
        let time = [[frame::TIME].as_slice(), &now.to_be_bytes()].concat();
        self.enqueue(time, now);
    }
}

/// The internet returning after an outage; never, where Windows can't say.
async fn network_back() {
    match Online::watch() {
        Some(online) => online.back().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{Mutex, MutexGuard},
        task::Waker,
    };

    use bytes::Bytes;

    use super::*;
    use crate::jam::message::Permissions;

    #[derive(Default)]
    struct Line {
        sent: VecDeque<Vec<u8>>,
        inbound: VecDeque<Incoming>,
        waker: Option<Waker>,
        pings: u32,
        connections: u32,
    }

    /// Stands in for every connection a session makes.
    #[derive(Clone, Default)]
    struct Relay(Arc<Mutex<Line>>);

    impl Relay {
        fn line(&self) -> MutexGuard<'_, Line> {
            self.0.lock().unwrap()
        }

        fn push(&self, incoming: Incoming) {
            let mut line = self.line();
            line.inbound.push_back(incoming);
            if let Some(waker) = line.waker.take() {
                waker.wake();
            }
        }

        fn take(&self) -> Option<Incoming> {
            self.line().inbound.pop_front()
        }

        fn session(&self, role: Role) -> (Session, mpsc::Receiver<Event>) {
            let relay = self.clone();
            let connect = move |_: [u8; 16]| {
                relay.line().connections += 1;
                Box::new(relay.clone()) as Box<dyn Transport>
            };
            let (sender, events) = mpsc::channel(EVENT_BUFFER);
            let offset = Arc::new(AtomicI64::new(clock::UNKNOWN));
            (
                Session::new(role, Box::new(connect), sender, offset),
                events,
            )
        }
    }

    impl Transport for Relay {
        fn send(&mut self, frame: Vec<u8>) {
            self.line().sent.push_back(frame);
            self.push(Incoming::Sent);
        }

        fn ping(&mut self) {
            self.line().pings += 1;
        }

        fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Incoming> {
            let mut line = self.line();
            match line.inbound.pop_front() {
                Some(incoming) => Poll::Ready(incoming),
                None => {
                    line.waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
    }

    /// A session run by hand, on its own clock.
    struct Rig {
        session: Session,
        relay: Relay,
        events: mpsc::Receiver<Event>,
        now: i64,
    }

    impl Rig {
        fn new(role: Role) -> Self {
            let relay = Relay::default();
            let (mut session, events) = relay.session(role);
            session.start(0);
            let mut rig = Self {
                session,
                relay,
                events,
                now: 0,
            };
            rig.settle();
            rig
        }

        fn host() -> Self {
            Self::new(Role::Host(Box::default()))
        }

        fn guest(invite: &Invite) -> Self {
            let guest = Guest::new(invite.clone(), "Ada".into());
            Self::new(Role::Guest(Box::new(guest)))
        }

        fn settle(&mut self) {
            while let Some(incoming) = self.relay.take() {
                self.session.incoming(incoming, self.now);
            }
        }

        fn hear(&mut self, frame: &[u8]) {
            self.relay
                .push(Incoming::Frame(Bytes::copy_from_slice(frame)));
            self.settle();
        }

        fn lose_connection(&mut self) {
            self.relay.push(Incoming::Broken);
            self.settle();
        }

        fn tell(&mut self, command: Command) {
            self.session.command(command, self.now);
            self.settle();
        }

        fn wait(&mut self, ms: i64) {
            self.now += ms;
            self.session.tick(self.now);
            self.settle();
        }

        fn event(&mut self) -> Event {
            self.events.try_recv().expect("an event")
        }

        fn is_quiet(&mut self) -> bool {
            self.events.try_recv().is_err()
        }

        fn pop(&self) -> Vec<u8> {
            self.relay.line().sent.pop_front().expect("a frame")
        }

        /// The next frame that isn't a clock probe.
        fn sent(&self) -> Vec<u8> {
            loop {
                let frame = self.pop();
                if frame[0] != frame::TIME {
                    return frame;
                }
            }
        }

        /// Opens the room and gives its invite.
        fn hosting(&mut self) -> Invite {
            assert_eq!(self.sent().len(), 65);
            self.hear(&welcome(0, frame::HOST_PRESENT | frame::CREATED));
            let Event::Hosting(invite) = self.event() else {
                panic!("the room should be open");
            };
            assert_eq!(self.event(), Event::Locked(false));
            invite
        }
    }

    fn welcome(slot: u8, flags: u8) -> Vec<u8> {
        [[0x81, slot].as_slice(), &[0; 8], &[slot; 16], &[flags]].concat()
    }

    fn framed(head: &[u8], rest: &[u8]) -> Vec<u8> {
        [head, rest].concat()
    }

    fn roster(recipient: u8) -> Message {
        Message::Roster {
            members: (0..3).map(|slot| Member::new(slot, "Ada")).collect(),
            permissions: Permissions {
                add: true,
                control: false,
            },
            recipient,
        }
    }

    /// A host to seal messages by hand, and the guest in slot 1 it let in.
    struct Visit {
        host: Host,
        sequence: Sequence,
        guest: Rig,
    }

    impl Visit {
        fn new() -> Self {
            let mut host = Host::default();
            let guest = Rig::guest(&host.invite);
            let knock = guest.sent();
            let key = knock[1..].first_chunk().unwrap();
            assert!(matches!(host.knock(1, key, &knock[33..]), Decision::Ask(_)));
            assert!(host.approve(1) && host.joined(1, key).is_some());
            let mut sequence = Sequence::default();
            sequence.reconnect().unwrap();
            Self {
                host,
                sequence,
                guest,
            }
        }

        fn joined() -> Self {
            let mut visit = Self::new();
            visit.guest.hear(&welcome(1, frame::HOST_PRESENT));
            visit
        }

        fn seal(&mut self, message: &Message) -> Vec<u8> {
            let plain = message.encode().unwrap();
            let cipher = self.host.recipient(1).unwrap();
            cipher.seal(&[0x91], &plain, &mut self.sequence).unwrap()
        }

        fn say(&mut self, message: &Message) {
            let frame = self.seal(message);
            self.guest.hear(&frame);
        }
    }

    #[test]
    fn a_guest_is_let_in_heard_and_thrown_out() {
        let mut host = Rig::host();
        assert_eq!(host.session.clock.relay_time(0), None);
        let invite = host.hosting();
        assert_eq!(host.session.clock.relay_time(0), Some(0));
        let mut guest = Rig::guest(&invite);
        let knock = guest.sent();
        assert!(knock[0] == frame::KNOCK && knock.len() <= 256);
        guest.hear(&[0x82]);
        assert_eq!(guest.event(), Event::Waiting);

        let member = Member::new(1, "Ada");
        host.hear(&framed(&[0x83, 1], &knock[1..]));
        assert_eq!(host.event(), Event::Knock(member.clone()));
        host.tell(Command::Approve(1));
        assert_eq!(host.sent(), [frame::APPROVE, 1]);
        guest.hear(&welcome(1, frame::HOST_PRESENT));
        assert!(guest.is_quiet(), "only the relay has spoken");
        host.hear(&framed(&[0x84, 1], &knock[1..33]));
        assert_eq!(host.event(), Event::Joined(member));

        host.tell(Command::Send(roster(0), None));
        let sealed = host.sent();
        assert_eq!(sealed[..2], [frame::TO_SLOT, 1]);
        guest.hear(&framed(&[0x91], &sealed[2..]));
        assert_eq!(guest.event(), Event::Connected);
        assert_eq!(guest.event(), Event::Message(roster(1), 0));

        let request = Message::Request {
            entry_id: 1,
            action: Action::Next,
        };
        guest.tell(Command::Send(request.clone(), None));
        let sent = guest.sent();
        assert_eq!(sent[0], frame::TO_HOST);
        let forwarded = framed(&[0x90, 1], &sent[1..]);
        host.hear(&forwarded);
        assert_eq!(host.event(), Event::Message(request, 1));
        for _ in 0..3 {
            host.hear(&forwarded);
        }
        assert_eq!(host.event(), Event::Left(1), "replays are hostile");
        assert_eq!(host.sent(), [frame::KICK, 1]);
        guest.hear(&[0x89, 4]);
        assert_eq!(guest.event(), Event::Closed(Close::Removed));
        assert!(guest.session.socket.is_none());
    }

    #[test]
    fn a_roster_for_another_guest_ends_it() {
        let mut visit = Visit::new();
        visit.guest.hear(&welcome(2, frame::HOST_PRESENT));
        visit.say(&roster(1));
        assert_eq!(visit.guest.event(), Event::Closed(Close::Unavailable));
    }

    #[test]
    fn forgeries_and_floods_end_it() {
        for (forged, limit, reason) in
            [(true, 4, Close::Unavailable), (false, 601, Close::Flooding)]
        {
            let mut visit = Visit::joined();
            for index in 1..=limit {
                let mut frame = visit.seal(&roster(1));
                if forged && index > 1 {
                    *frame.last_mut().unwrap() ^= 1;
                }
                visit.guest.hear(&frame);
                if index < limit {
                    while let Ok(event) = visit.guest.events.try_recv() {
                        assert!(!matches!(event, Event::Closed(_)), "{index}");
                    }
                }
            }
            assert_eq!(visit.guest.event(), Event::Closed(reason));
        }
    }

    #[test]
    fn coming_back_takes_a_whole_new_snapshot() {
        for (host_lost, replaced) in [(true, false), (true, true), (false, false)] {
            let mut visit = Visit::joined();
            let original = visit.seal(&roster(1));
            visit.guest.hear(&original);
            assert_eq!(visit.guest.event(), Event::Connected);
            visit.guest.event();
            let delayed = visit.seal(&roster(1));
            if host_lost {
                if !replaced {
                    visit.guest.hear(&[0x87]);
                    for _ in 0..3 {
                        visit.guest.hear(&original);
                    }
                }
                visit.sequence.reconnect().unwrap();
                visit.guest.hear(&[0x88]);
                assert_eq!(visit.guest.event(), Event::HostAway);
            } else {
                visit.guest.lose_connection();
                assert_eq!(visit.guest.event(), Event::Reconnecting);
                visit.guest.wait(1_400);
                assert_eq!(visit.guest.sent()[0], frame::RESUME);
                visit.guest.hear(&welcome(1, frame::HOST_PRESENT));
            }
            let resync = Message::Request {
                entry_id: 0,
                action: Action::Resync,
            };
            // The host may refuse one, so another follows.
            for wait in [0, 5_000] {
                visit.guest.wait(wait);
                let request = visit.guest.sent();
                let request = visit.host.request(1, &request[1..], 0);
                assert_eq!(request, Received::Request(resync.clone()));
            }
            visit.guest.hear(&original);
            if host_lost {
                visit.guest.hear(&delayed);
            }
            let queue = Message::Queue {
                rev: 7,
                entries: Vec::new(),
            };
            let state = State {
                queue_rev: 7,
                entry_id: 0,
                position_ms: 0,
                at_relay_ms: 0,
                playing: false,
            };
            visit.say(&Message::Refused(Refusal::Limit));
            visit.say(&roster(1));
            visit.say(&queue);
            visit.say(&Message::State(State {
                queue_rev: 6,
                ..state
            }));
            visit.say(&Message::State(State {
                at_relay_ms: i64::MAX,
                ..state
            }));
            assert!(visit.guest.is_quiet());
            assert!(visit.guest.session.is_set(Timer::Timeout));
            visit.say(&Message::State(state));
            let back = if host_lost {
                Event::HostBack
            } else {
                Event::Connected
            };
            assert_eq!(visit.guest.event(), back);
            for message in [roster(1), queue, Message::State(state)] {
                assert_eq!(visit.guest.event(), Event::Message(message, 0));
            }
            assert!(!visit.guest.session.is_set(Timer::Timeout));
            assert!(!visit.guest.session.is_set(Timer::Resync));
        }
    }

    #[test]
    fn an_offline_guest_has_longer_than_a_missing_host() {
        for (offline, limit) in [(true, 3_600_000), (false, 300_000)] {
            let mut guest = Visit::joined().guest;
            if offline {
                guest.lose_connection();
                assert_eq!(guest.event(), Event::Reconnecting);
            } else {
                guest.hear(&[0x87]);
                assert_eq!(guest.event(), Event::HostAway);
                guest.hear(&[0x88]);
            }
            assert!(!guest.session.expired(limit - 1));
            // Whatever arrives after a sleep, the deadline comes first.
            guest.now = limit;
            guest.hear(&[0x88]);
            assert_eq!(guest.event(), Event::Closed(Close::HostGone));
        }
    }

    #[test]
    fn only_someone_let_in_gets_their_place_back() {
        let mut guest = Visit::new().guest;
        guest.hear(&[0x89, 5]);
        assert_eq!(guest.event(), Event::Closed(Close::Denied));
        let mut guest = Visit::joined().guest;
        guest.hear(&[0x89, 5]);
        assert_eq!(guest.event(), Event::Closed(Close::Expired));

        let mut guest = Rig::guest(&Host::default().invite);
        let first = guest.sent();
        guest.hear(&[0x82]);
        assert_eq!(guest.event(), Event::Waiting);
        let approval = guest.session.timers[Timer::Approval as usize];
        guest.lose_connection();
        assert_eq!(guest.event(), Event::Reconnecting);
        guest.wait(1_400);
        let second = guest.sent();
        assert_eq!(second[0], frame::KNOCK);
        assert_ne!(first[1..33], second[1..33], "a key is used once");
        guest.hear(&[0x82]);
        assert_eq!(guest.event(), Event::Waiting);
        assert_eq!(guest.session.timers[Timer::Approval as usize], approval);
        guest.hear(&[0x89, 6]);
        assert_eq!(guest.event(), Event::Closed(Close::Full));
    }

    #[test]
    fn a_busy_relay_is_tried_again() {
        for reason in [6, 8] {
            let mut host = Rig::host();
            host.hosting();
            let mut guest = Visit::joined().guest;
            for (rig, hello) in [(&mut host, frame::OPEN_HOST), (&mut guest, frame::RESUME)] {
                rig.lose_connection();
                assert_eq!(rig.event(), Event::Reconnecting);
                rig.wait(1_400);
                assert_eq!(rig.sent()[0], hello);
                rig.hear(&[0x89, reason]);
                assert!(rig.is_quiet());
                assert!(rig.session.is_set(Timer::Reconnect));
            }
        }
    }

    #[test]
    fn a_silent_connection_is_replaced_and_a_returning_network_hurries_it() {
        let mut host = Rig::host();
        host.hosting();
        host.wait(PING_EVERY);
        host.relay.push(Incoming::Pong);
        host.settle();
        host.wait(PING_EVERY);
        assert_eq!(host.relay.line().pings, 2);
        assert!(host.is_quiet());
        host.wait(PING_EVERY);
        assert_eq!(host.event(), Event::Reconnecting);
        assert_eq!(host.relay.line().pings, 2);
        assert_eq!(host.relay.line().connections, 1);
        host.session.network_back(host.now);
        assert_eq!(host.relay.line().connections, 2);
    }

    #[test]
    fn a_returning_host_forgets_whoever_the_relay_did() {
        let mut host = Rig::host();
        let invite = host.hosting();
        let mut knocks = Vec::new();
        for slot in 1..=2 {
            let knock = framed(&[0x83, slot], &Rig::guest(&invite).sent()[1..]);
            host.hear(&knock);
            assert_eq!(host.event(), Event::Knock(Member::new(slot, "Ada")));
            host.tell(Command::Approve(slot));
            assert_eq!(host.sent(), [frame::APPROVE, slot]);
            knocks.push(knock);
        }
        host.lose_connection();
        assert_eq!(host.event(), Event::Reconnecting);
        host.wait(1_400);
        assert_eq!(host.sent()[0], frame::OPEN_HOST);
        host.hear(&welcome(0, frame::HOST_PRESENT));
        assert_eq!(host.event(), Event::Hosting(invite));
        assert_eq!(host.event(), Event::Locked(false));
        host.hear(&[0x85, 1]);
        assert_eq!(host.event(), Event::Away(1));
        let probe = host.pop();
        assert_eq!(probe[0], frame::TIME);
        host.hear(&[[0x92].as_slice(), &probe[1..], &[0; 8]].concat());
        assert_eq!(host.event(), Event::Left(2));
        // The relay never heard the yes, so it goes again.
        host.hear(&knocks[0]);
        assert_eq!(host.sent(), [frame::APPROVE, 1]);

        host.lose_connection();
        assert_eq!(host.event(), Event::Reconnecting);
        host.wait(1_400);
        host.hear(&welcome(0, frame::HOST_PRESENT | frame::CREATED));
        assert_eq!(host.event(), Event::Closed(Close::HostGone));
    }

    #[test]
    fn an_app_that_stops_listening_ends_it() {
        let mut host = Rig::host();
        for _ in 0..=EVENT_BUFFER {
            host.session.emit(Event::Waiting);
        }
        assert!(host.session.events.is_none());
        assert!(host.session.socket.is_none());
        for _ in 0..EVENT_BUFFER {
            assert_eq!(host.event(), Event::Waiting);
        }
        assert!(host.is_quiet());
    }

    #[tokio::test]
    async fn leaving_tells_the_relay_and_waits_for_it() {
        let relay = Relay::default();
        let (session, mut events) = relay.session(Role::Host(Box::default()));
        let (commands, inbox) = mpsc::unbounded_channel();
        let task = tokio::spawn(session.run(inbox));
        let opened = welcome(0, frame::HOST_PRESENT | frame::CREATED);
        relay.push(Incoming::Frame(opened.into()));
        assert!(matches!(events.recv().await, Some(Event::Hosting(_))));
        assert_eq!(events.recv().await, Some(Event::Locked(false)));
        drop(commands);
        assert_eq!(events.recv().await, Some(Event::Closed(Close::Ended)));
        assert_eq!(events.recv().await, None);
        while relay.line().sent.back() != Some(&vec![frame::END]) {
            tokio::task::yield_now().await;
        }
        assert!(!task.is_finished());
        relay.push(Incoming::Broken);
        task.await.unwrap();
    }
}
