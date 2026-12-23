//! A Jam's WebSocket, polled by the session's one task.

use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll, ready},
};

use bytes::Bytes;
use futures_util::{Sink, Stream};
use reqwest::Upgraded;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::protocol::{Message, Role, WebSocketConfig},
};

use super::frame;
use crate::http;

pub enum Incoming {
    /// The last frame went out, so there is room for the next.
    Sent,
    Frame(Bytes),
    Pong,
    /// Never opened, or closed since.
    Broken,
    /// Text, which the relay never sends.
    Malformed,
}

pub trait Transport: Send {
    /// One at a time: the next waits for `Incoming::Sent`.
    fn send(&mut self, frame: Vec<u8>);
    fn ping(&mut self);
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Incoming>;
}

type Channel = WebSocketStream<Upgraded>;

enum State {
    Opening(Pin<Box<dyn Future<Output = Option<Channel>> + Send>>),
    Open(Box<Channel>),
    Closed,
}

struct Socket {
    state: State,
    outgoing: VecDeque<Message>,
    sending: bool,
    flushing: bool,
}

/// Starts connecting to `room`; what is sent meanwhile goes once it's open.
pub fn connect(room: [u8; 16]) -> Box<dyn Transport> {
    Box::new(Socket {
        state: State::Opening(Box::pin(open(room))),
        outgoing: VecDeque::new(),
        sending: false,
        flushing: false,
    })
}

async fn open(room: [u8; 16]) -> Option<Channel> {
    let room = format!("{:032x}", u128::from_be_bytes(room));
    let connection = http::jam_socket(&room).await?;
    let config = WebSocketConfig::default()
        .read_buffer_size(4_096)
        .max_message_size(Some(frame::LIMIT))
        .max_frame_size(Some(frame::LIMIT));
    Some(WebSocketStream::from_raw_socket(connection, Role::Client, Some(config)).await)
}

impl Transport for Socket {
    fn send(&mut self, frame: Vec<u8>) {
        self.sending = true;
        self.outgoing.push_back(Message::Binary(frame.into()));
    }

    fn ping(&mut self) {
        self.outgoing.push_back(Message::Ping(Bytes::new()));
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Incoming> {
        let incoming = ready!(self.advance(cx));
        if matches!(incoming, Incoming::Broken | Incoming::Malformed) {
            self.state = State::Closed;
        }
        Poll::Ready(incoming)
    }
}

impl Socket {
    fn advance(&mut self, cx: &mut Context<'_>) -> Poll<Incoming> {
        if let State::Opening(opening) = &mut self.state {
            let Some(channel) = ready!(opening.as_mut().poll(cx)) else {
                return Poll::Ready(Incoming::Broken);
            };
            self.state = State::Open(Box::new(channel));
        }
        let State::Open(channel) = &mut self.state else {
            return Poll::Ready(Incoming::Broken);
        };
        let mut channel = Pin::new(&mut **channel);
        while !self.outgoing.is_empty()
            && let Poll::Ready(ready) = channel.as_mut().poll_ready(cx)
        {
            let next = self.outgoing.pop_front();
            let sent = ready.is_ok()
                && next.is_none_or(|message| channel.as_mut().start_send(message).is_ok());
            if !sent {
                return Poll::Ready(Incoming::Broken);
            }
            self.flushing = true;
        }
        if self.flushing
            && let Poll::Ready(flushed) = channel.as_mut().poll_flush(cx)
        {
            if flushed.is_err() {
                return Poll::Ready(Incoming::Broken);
            }
            self.flushing = false;
            if self.sending && self.outgoing.is_empty() {
                self.sending = false;
                return Poll::Ready(Incoming::Sent);
            }
        }
        loop {
            let incoming = match ready!(channel.as_mut().poll_next(cx)) {
                Some(Ok(Message::Binary(frame))) => Incoming::Frame(frame),
                Some(Ok(Message::Pong(_))) => Incoming::Pong,
                Some(Ok(Message::Text(_))) => Incoming::Malformed,
                // Polling again sends the answer to a ping.
                Some(Ok(Message::Ping(_) | Message::Frame(_))) => continue,
                Some(Ok(Message::Close(_)) | Err(_)) | None => Incoming::Broken,
            };
            return Poll::Ready(incoming);
        }
    }
}
