//! What waits to go to the relay, kept under its limits.

use std::{collections::VecDeque, sync::Arc};

use super::{
    cipher::Sequence,
    clock::Bucket,
    frame,
    host::Host,
    message::{Message, encode_roster},
};

/// More waiting than any real use queues up.
const COMMAND_LIMIT: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Roster,
    Queue,
    State,
    Refused,
}

struct Delivery {
    kind: Kind,
    slot: u8,
    bytes: Arc<[u8]>,
}

pub enum Step {
    Send(Vec<u8>),
    /// Over the relay's limit for now.
    Wait,
    Idle,
}

/// Holds only the latest of each kind per guest while the relay catches up.
pub struct Outbox {
    commands: VecDeque<Vec<u8>>,
    deliveries: VecDeque<Delivery>,
    bucket: Bucket,
}

impl Default for Outbox {
    fn default() -> Self {
        Self {
            commands: VecDeque::new(),
            deliveries: VecDeque::new(),
            // Under the relay's 120: a slow link can deliver seconds of frames
            // at once, and too many end the Jam.
            bucket: Bucket::new(110, 500),
        }
    }
}

impl Outbox {
    pub fn clear(&mut self) {
        self.commands.clear();
        self.deliveries.clear();
    }

    pub fn discard(&mut self, slot: u8) {
        self.deliveries.retain(|delivery| delivery.slot != slot);
    }

    /// Queues a whole frame; false once too many wait.
    pub fn enqueue(&mut self, frame: Vec<u8>) -> bool {
        let room = self.commands.len() < COMMAND_LIMIT;
        if room {
            self.commands.push_back(frame);
        }
        room
    }

    /// Queues a host's message for each of `slots`, to be sealed as it goes.
    pub fn publish(&mut self, message: &Message, slots: &[u8]) -> Option<()> {
        let kind = match message {
            Message::Roster { .. } => Kind::Roster,
            Message::Queue { .. } => Kind::Queue,
            Message::State(_) => Kind::State,
            Message::Refused(_) => Kind::Refused,
            Message::Knock { .. } | Message::Request { .. } => return None,
        };
        // A new queue also outdates the state waiting for the old one.
        self.deliveries.retain(|old| {
            let outdated = old.kind == kind || (kind == Kind::Queue && old.kind == Kind::State);
            !(outdated && slots.contains(&old.slot))
        });
        if let Message::Roster {
            members,
            permissions,
            ..
        } = message
        {
            for member in members.iter().filter(|m| slots.contains(&m.slot)) {
                let bytes = encode_roster(members, *permissions, member.slot)?;
                self.deliver(kind, member.slot, bytes.into());
            }
        } else {
            let bytes: Arc<[u8]> = message.encode()?.into();
            for &slot in slots {
                self.deliver(kind, slot, Arc::clone(&bytes));
            }
        }
        Some(())
    }

    fn deliver(&mut self, kind: Kind, slot: u8, bytes: Arc<[u8]>) {
        self.deliveries.push_back(Delivery { kind, slot, bytes });
    }

    /// The next frame to send; `host` seals what it publishes. None once the
    /// nonces run out.
    pub fn next(&mut self, host: Option<&Host>, sequence: &mut Sequence, now: i64) -> Option<Step> {
        if let Some(command) = self.commands.front() {
            let limited = matches!(
                command.first(),
                Some(&(frame::APPROVE | frame::DENY | frame::KICK | frame::LOCK))
            );
            if limited && !self.bucket.take(now) {
                return Some(Step::Wait);
            }
            return self.commands.pop_front().map(Step::Send);
        }
        let Some(host) = host else {
            return Some(Step::Idle);
        };
        while let Some(delivery) = self.deliveries.front() {
            let Some(cipher) = host.recipient(delivery.slot) else {
                self.deliveries.pop_front();
                continue;
            };
            if !self.bucket.take(now) {
                return Some(Step::Wait);
            }
            let head = [frame::TO_SLOT, delivery.slot];
            let sealed = cipher.seal(&head, &delivery.bytes, sequence)?;
            self.deliveries.pop_front();
            return Some(Step::Send(sealed));
        }
        Some(Step::Idle)
    }
}
