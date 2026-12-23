//! Seals a Jam's messages between its host and one guest, so the relay can't
//! read, change or replay them.

use chacha20poly1305::{AeadInPlace, ChaCha20Poly1305, KeyInit};
use hkdf::Hkdf;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

use super::invite::{Invite, VERSION};

const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).expect("Windows gives random bytes");
    bytes
}

/// One counter for every recipient, used up before sealing even if the socket then drops.
#[derive(Default)]
pub struct Sequence {
    connection: u32,
    counter: u64,
}

impl Sequence {
    /// Before each new socket sends; none once the numbers run out.
    pub fn reconnect(&mut self) -> Option<()> {
        self.connection = self.connection.checked_add(1)?;
        self.counter = 0;
        Some(())
    }

    fn nonce(&mut self) -> Option<[u8; NONCE_LEN]> {
        let counter = self.counter;
        self.counter = counter.checked_add(1)?;
        let mut nonce = [0; NONCE_LEN];
        nonce[..4].copy_from_slice(&self.connection.to_be_bytes());
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        Some(nonce)
    }
}

pub struct Cipher {
    to_host: ChaCha20Poly1305,
    to_guest: ChaCha20Poly1305,
    room: [u8; 16],
    hosting: bool,
    /// The greatest nonce accepted, across reconnections.
    last: [u8; NONCE_LEN],
}

impl Cipher {
    /// The host's side with a guest's key, the guest's own without.
    pub fn new(invite: &Invite, own: &StaticSecret, guest_key: Option<&[u8; 32]>) -> Option<Self> {
        let peer = PublicKey::from(*guest_key.unwrap_or(&invite.host_key));
        let shared = own.diffie_hellman(&peer);
        if !shared.was_contributory() {
            return None;
        }
        let room = invite.room();
        let guest = guest_key.map_or_else(|| PublicKey::from(own).to_bytes(), |key| *key);
        let info = [
            b"lily-jam pair v1".as_slice(),
            &room,
            &guest,
            &invite.host_key,
        ];
        let mut pair = [0u8; 32];
        Hkdf::<Sha256>::new(Some(&invite.secret), shared.as_bytes())
            .expand_multi_info(&info, &mut pair)
            .ok()?;
        let pair = Hkdf::<Sha256>::new(None, &pair);
        let derive = |label: &[u8]| {
            let mut key = [0u8; 32];
            pair.expand(label, &mut key).ok()?;
            Some(ChaCha20Poly1305::new((&key).into()))
        };
        Some(Self {
            to_host: derive(b"lily-jam g2h")?,
            to_guest: derive(b"lily-jam h2g")?,
            room,
            hosting: guest_key.is_some(),
            last: [0; NONCE_LEN],
        })
    }

    /// The key and the authenticated context towards the guest or the host.
    fn direction(&self, to_guest: bool) -> (&ChaCha20Poly1305, [u8; 26]) {
        let mut context = [0; 26];
        context[..8].copy_from_slice(b"lily-jam");
        context[8] = VERSION;
        context[9..25].copy_from_slice(&self.room);
        context[25] = u8::from(to_guest);
        let key = if to_guest {
            &self.to_guest
        } else {
            &self.to_host
        };
        (key, context)
    }

    /// A whole frame: `head` as it is, then `plain` sealed. None once the nonces run out.
    pub fn seal(&self, head: &[u8], plain: &[u8], sequence: &mut Sequence) -> Option<Vec<u8>> {
        let nonce = sequence.nonce()?;
        let (key, context) = self.direction(self.hosting);
        let body = head.len() + NONCE_LEN;
        let mut frame = Vec::with_capacity(body + plain.len() + TAG_LEN);
        frame.extend_from_slice(head);
        frame.extend_from_slice(&nonce);
        frame.extend_from_slice(plain);
        let tag = key
            .encrypt_in_place_detached((&nonce).into(), &context, &mut frame[body..])
            .ok()?;
        frame.extend_from_slice(&tag);
        Some(frame)
    }

    pub fn open(&mut self, sealed: &[u8]) -> Option<Vec<u8>> {
        let (nonce, rest) = sealed.split_first_chunk::<NONCE_LEN>()?;
        let (body, tag) = rest.split_last_chunk::<TAG_LEN>()?;
        if nonce[..4] == [0; 4] || *nonce <= self.last {
            return None;
        }
        let (key, context) = self.direction(!self.hosting);
        let mut plain = body.to_vec();
        key.decrypt_in_place_detached(nonce.into(), &context, &mut plain, tag.into())
            .ok()?;
        // Only once authenticated, or a forged counter could shut out real ones.
        self.last = *nonce;
        Some(plain)
    }

    /// A returning host opens a new socket, so even the old one's delayed frames are stale.
    pub fn host_went_away(&mut self) {
        if self.last != [0; NONCE_LEN] {
            self.last[4..].fill(u8::MAX);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jam::message::{Message, Refusal};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn key() -> StaticSecret {
        StaticSecret::from(random::<32>())
    }

    fn connected() -> Sequence {
        let mut sequence = Sequence::default();
        sequence.reconnect().unwrap();
        sequence
    }

    /// The protocol's own test values, from an independent implementation.
    #[test]
    fn matches_the_protocols_vector() {
        let host = StaticSecret::from(std::array::from_fn::<u8, 32, _>(|at| at as u8));
        let guest = StaticSecret::from(std::array::from_fn::<u8, 32, _>(|at| at as u8 + 0x20));
        let invite = Invite {
            secret: std::array::from_fn(|at| at as u8 + 0x40),
            host_key: PublicKey::from(&host).to_bytes(),
        };
        assert_eq!(
            invite.app_link(),
            "lily://jam/AUBBQkNERUZHSElKS0xNTk-PQMWtto8lYkrlshTqdnpuyU2CnT17XhrRum8-ITgoXw"
        );
        assert_eq!(hex(&invite.room()), "5481dc956527fe6fab10698b0102db6a");
        let guest_key = PublicKey::from(&guest).to_bytes();
        assert_eq!(
            hex(&guest_key),
            "358072d6365880d1aeea329adf9121383851ed21a28e3b75e965d0d2cd166254"
        );
        let mut receiver = Cipher::new(&invite, &host, Some(&guest_key)).unwrap();
        let mut sender = Cipher::new(&invite, &guest, None).unwrap();
        let knock = Message::Knock { name: "Ada".into() }.encode().unwrap();
        assert_eq!(hex(&knock), "52050a03416461");
        let sealed = sender.seal(&[], &knock, &mut connected()).unwrap();
        assert_eq!(
            hex(&sealed),
            "0000000100000000000000004d5338d00628bcde650e01d2e915f8cbac8937ddc1219a"
        );
        assert_eq!(receiver.open(&sealed), Some(knock));
        let refusal = Message::Refused(Refusal::Permission).encode().unwrap();
        assert_eq!(hex(&refusal), "22020801");
        let sealed = receiver.seal(&[], &refusal, &mut connected()).unwrap();
        assert_eq!(
            hex(&sealed),
            "0000000100000000000000004702c38bc4f246ae77a96a210e0c9ab30305ae4c"
        );
        assert_eq!(sender.open(&sealed), Some(refusal));
    }

    #[test]
    fn opens_only_fresh_seals_meant_for_it() {
        let (host, guest) = (key(), key());
        let invite = Invite::new(PublicKey::from(&host).to_bytes());
        let guest_key = PublicKey::from(&guest).to_bytes();
        let mut sender = Cipher::new(&invite, &host, Some(&guest_key)).unwrap();
        let mut receiver = Cipher::new(&invite, &guest, None).unwrap();
        let mut sequence = connected();
        let seal = |sequence: &mut Sequence| sender.seal(&[], &[1, 2, 3], sequence).unwrap();
        let [a, b, c] = std::array::from_fn(|_| seal(&mut sequence));
        sequence.reconnect().unwrap();
        let d = seal(&mut sequence);
        assert_eq!(sender.open(&a), None, "its own direction");
        let mut other = Cipher::new(&invite, &key(), None).unwrap();
        assert_eq!(other.open(&a), None);
        let mut elsewhere = Invite::new(PublicKey::from(&key()).to_bytes());
        elsewhere.secret = invite.secret;
        let mut wrong_room = Cipher::new(&elsewhere, &guest, None).unwrap();
        assert_eq!(wrong_room.open(&a), None);
        let mut forged = d.clone();
        forged[0] = 0xFF;
        assert_eq!(receiver.open(&forged), None);
        assert_eq!(receiver.open(&b), Some(vec![1, 2, 3]));
        assert_eq!(receiver.open(&b), None, "replayed");
        assert_eq!(receiver.open(&a), None, "late");
        receiver.host_went_away();
        assert_eq!(receiver.open(&c), None, "from the old connection");
        assert!(receiver.open(&d).is_some());
        for cut in 0..NONCE_LEN + TAG_LEN {
            assert_eq!(receiver.open(&d[..cut]), None);
        }
        assert!(Cipher::new(&invite, &host, Some(&[0; 32])).is_none());
    }

    #[test]
    fn ends_before_a_nonce_could_repeat() {
        let mut sequence = connected();
        sequence.counter = u64::MAX;
        assert_eq!(sequence.nonce(), None);
        sequence.connection = u32::MAX;
        assert_eq!(sequence.reconnect(), None);
    }
}
