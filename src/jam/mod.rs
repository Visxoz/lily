//! A Jam: up to eight people listening together. The host's app decides
//! everything; a relay passes on sealed frames it can't read.
//!
//! `Jam::host` or `Jam::join` starts one Tokio task that owns the whole
//! session and gives back a handle and its events. On the UI thread:
//!
//! ```ignore
//! let (jam, mut events) = Jam::join(&self.rt, invite, &name);
//! slint::spawn_local(async move {
//!     while let Some(event) = events.recv().await { /* still this Jam? */ }
//!     // Over, with or without a last `Event::Closed`.
//! });
//! jam.send(Command::Approve(slot));
//! ```
//!
//! - Commands never block or fail, and run in the order sent.
//! - Dropping the handle leaves the Jam, telling the relay in the background;
//!   `Jam::leave` hands back the task, for a quit to wait on.
//! - The events end once the Jam is over. The last is `Event::Closed`, unless
//!   the task panicked or the UI fell 128 events behind.

mod cipher;
mod clock;
mod frame;
mod host;
mod invite;
mod message;
mod outbox;
mod session;
mod socket;

use std::sync::{Arc, atomic::AtomicI64};

use tokio::{runtime::Handle, sync::mpsc, task::JoinHandle};

pub use clock::{Bucket, Minute, ticks};
pub use frame::Close;
pub use host::GUEST_LIMIT;
pub use invite::{Invite, is_private_text};
pub use message::{
    Action, DAY_S, Entry, Member, Message, NAME_LEN, Permissions, QUEUE_LIMIT, Refusal, State,
    clean_name,
};
pub use session::{Command, Event};

use session::{Guest, Role, Session};

/// A Jam under way, left when dropped.
pub struct Jam {
    commands: mpsc::UnboundedSender<Command>,
    offset: Arc<AtomicI64>,
    task: JoinHandle<()>,
}

impl Jam {
    /// Starts a Jam; `Event::Hosting` brings its invite.
    pub fn host(runtime: &Handle) -> (Self, mpsc::Receiver<Event>) {
        Self::start(runtime, || Role::Host(Box::default()))
    }

    /// Asks to be let into a friend's Jam as `name`.
    pub fn join(runtime: &Handle, invite: Invite, name: &str) -> (Self, mpsc::Receiver<Event>) {
        let name = name.to_owned();
        Self::start(runtime, || Role::Guest(Box::new(Guest::new(invite, name))))
    }

    fn start(
        runtime: &Handle,
        role: impl FnOnce() -> Role + Send + 'static,
    ) -> (Self, mpsc::Receiver<Event>) {
        let (commands, inbox) = mpsc::unbounded_channel();
        let (events, updates) = mpsc::channel(session::EVENT_BUFFER);
        let offset = Arc::new(AtomicI64::new(clock::UNKNOWN));
        let shared = Arc::clone(&offset);
        let task = runtime.spawn(async move {
            Session::new(role(), Box::new(socket::connect), events, shared)
                .run(inbox)
                .await;
        });
        let jam = Self {
            commands,
            offset,
            task,
        };
        (jam, updates)
    }

    pub fn send(&self, command: Command) {
        // Fails only once the Jam is over, which its events say.
        let _ = self.commands.send(command);
    }

    /// The relay's clock, which everyone in the Jam shares; none until connected.
    pub fn relay_now_ms(&self) -> Option<i64> {
        clock::relay_time(&self.offset, ticks())
    }

    /// Leaves, or ends a Jam hosted here. The task is done within a second or so.
    pub fn leave(self) -> JoinHandle<()> {
        self.task
    }
}
