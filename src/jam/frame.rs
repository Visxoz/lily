//! The relay's frames, one to a binary WebSocket message. The first byte is
//! the type; numbers are big-endian.

/// The longest frame either way.
pub const LIMIT: usize = 8_192;

pub const OPEN_HOST: u8 = 0x01;
pub const KNOCK: u8 = 0x02;
pub const RESUME: u8 = 0x03;
pub const TO_SLOT: u8 = 0x10;
pub const TO_HOST: u8 = 0x11;
pub const APPROVE: u8 = 0x20;
pub const DENY: u8 = 0x21;
pub const KICK: u8 = 0x22;
pub const LOCK: u8 = 0x23;
pub const END: u8 = 0x24;
pub const TIME: u8 = 0x30;
pub const LEAVE: u8 = 0x31;

/// `WELCOME`'s flags.
pub const HOST_PRESENT: u8 = 1;
pub const LOCKED: u8 = 2;
pub const CREATED: u8 = 4;

/// Why a Jam is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Close {
    Ended,
    HostGone,
    Expired,
    Removed,
    Denied,
    Full,
    Locked,
    Flooding,
    UpgradeNeeded,
    Unavailable,
    NoSuchRoom,
}

impl Close {
    fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Ended,
            2 => Self::HostGone,
            3 => Self::Expired,
            4 => Self::Removed,
            5 => Self::Denied,
            6 => Self::Full,
            7 => Self::Locked,
            8 => Self::Flooding,
            9 => Self::UpgradeNeeded,
            10 => Self::Unavailable,
            11 => Self::NoSuchRoom,
            _ => return None,
        })
    }
}

/// A frame from the relay. No `Debug`, as some hold tokens and keys.
pub enum Frame<'a> {
    Welcome {
        slot: u8,
        relay: i64,
        token: [u8; 16],
        flags: u8,
    },
    Wait,
    Knocked {
        slot: u8,
        key: &'a [u8; 32],
        sealed: &'a [u8],
    },
    Joined {
        slot: u8,
        key: &'a [u8; 32],
    },
    Away(u8),
    Left(u8),
    HostAway,
    HostBack,
    Locked,
    Closed(Close),
    From {
        slot: u8,
        sealed: &'a [u8],
    },
    FromHost(&'a [u8]),
    Time {
        sent: i64,
        relay: i64,
    },
}

impl<'a> Frame<'a> {
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (&kind, body) = bytes.split_first()?;
        let slot = body.first().copied().unwrap_or(0);
        Some(match (kind, body.len()) {
            (0x81, 26) => {
                let token: [u8; 16] = body[9..25].try_into().ok()?;
                let flags = body[25];
                // Only a guest gets a token, and only the host can find the room new.
                let possible = if slot == 0 {
                    flags & HOST_PRESENT != 0 && token == [0; 16]
                } else {
                    flags & CREATED == 0
                };
                if flags > HOST_PRESENT | LOCKED | CREATED || !possible {
                    return None;
                }
                Self::Welcome {
                    slot,
                    relay: time(&body[1..])?,
                    token,
                    flags,
                }
            }
            (0x82, 0) => Self::Wait,
            (0x83, 62..=256) if slot > 0 => Self::Knocked {
                slot,
                key: body[1..].first_chunk()?,
                sealed: &body[33..],
            },
            (0x84, 33) if slot > 0 => Self::Joined {
                slot,
                key: body[1..].first_chunk()?,
            },
            (0x85, 1) if slot > 0 => Self::Away(slot),
            (0x86, 1) if slot > 0 => Self::Left(slot),
            (0x87, 0) => Self::HostAway,
            (0x88, 0) => Self::HostBack,
            (0x89, 1) => Self::Closed(Close::from_code(slot)?),
            (0x8A, 0) => Self::Locked,
            (0x90, 30..=512) if slot > 0 => Self::From {
                slot,
                sealed: &body[1..],
            },
            (0x91, 29..=8_190) => Self::FromHost(body),
            (0x92, 16) => Self::Time {
                sent: time(body)?,
                relay: time(&body[8..])?,
            },
            _ => return None,
        })
    }
}

/// Milliseconds, never past what fits in 63 bits.
fn time(bytes: &[u8]) -> Option<i64> {
    i64::try_from(u64::from_be_bytes(*bytes.first_chunk()?)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_exact_frames() {
        let mut welcome = vec![0; 27];
        (welcome[0], welcome[26]) = (0x81, HOST_PRESENT | CREATED);
        assert!(matches!(
            Frame::parse(&welcome),
            Some(Frame::Welcome {
                slot: 0,
                relay: 0,
                ..
            })
        ));
        let changed = |at: usize, value: u8| {
            let mut frame = welcome.clone();
            frame[at] = value;
            frame
        };
        for frame in [
            vec![],
            vec![0x81],
            vec![0x85, 0],
            vec![0x89, 0],
            vec![0x89, 12],
            vec![0x7F],
            [welcome.as_slice(), &[0]].concat(),
            changed(1, 1),
            changed(2, 0x80),
            changed(10, 1),
            changed(26, 8 | HOST_PRESENT),
            changed(26, CREATED),
            [[0x90, 1].as_slice(), &[0; 512]].concat(),
            [[0x91].as_slice(), &[0; 8_192]].concat(),
            [[0x92].as_slice(), &[255; 16]].concat(),
        ] {
            assert!(Frame::parse(&frame).is_none(), "{frame:?}");
        }
        assert!(matches!(
            Frame::parse(&[0x89, 11]),
            Some(Frame::Closed(Close::NoSuchRoom))
        ));
    }
}
