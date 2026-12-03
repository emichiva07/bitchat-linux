//! Noise XX sessions for private messages, wire-compatible with iOS
//! (`Noise/NoiseProtocol.swift`, `NoiseSession.swift`) and Android.
//!
//! The handshake is plain `Noise_XX_25519_ChaChaPoly_SHA256` with an empty
//! prologue and empty handshake payloads. Transport messages differ from the
//! spec in one way: every ciphertext is prefixed with its 4-byte big-endian
//! nonce, so frames that arrive out of order over the mesh still decrypt. The
//! receiver accepts each nonce once within a 1024-message sliding window.

use snow::{Builder, HandshakeState, StatelessTransportState};

use crate::peer_id::PeerId;

pub const PROTOCOL_NAME: &str = "Noise_XX_25519_ChaChaPoly_SHA256";
/// Size of handshake message 1 (`-> e`): tells a fresh initiation apart.
pub const XX_INITIAL_MESSAGE_SIZE: usize = 32;
/// iOS `NoiseSecurityConstants.maxHandshakeMessageSize`.
pub const MAX_HANDSHAKE_MESSAGE_SIZE: usize = 2048;
const NONCE_PREFIX: usize = 4;
const TAG_LEN: usize = 16;
const REPLAY_WINDOW: u64 = 1024;
/// Ring words: a 1024-nonce window spans up to 17 words, so a 16-word ring
/// would reuse the oldest word's slot. 32 never collides (as iOS does).
const RING_WORDS: u64 = 32;
/// Nonces ride in 4 bytes; iOS refuses to encrypt past `u32::MAX - 1`.
const NONCE_LIMIT: u64 = u32::MAX as u64 - 1;
const MAX_NOISE_MESSAGE: usize = 65_535;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum NoiseError {
    #[error("noise: {0}")]
    Snow(String),
    #[error("handshake message too large")]
    TooLarge,
    #[error("handshake already complete")]
    Complete,
    #[error("ciphertext too short")]
    Short,
    #[error("replayed or too-old nonce")]
    Replay,
    #[error("nonce space exhausted, rekey required")]
    NonceExhausted,
    #[error("remote static key does not match its peer ID")]
    WrongPeer,
}

impl From<snow::Error> for NoiseError {
    fn from(e: snow::Error) -> Self {
        NoiseError::Snow(e.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Initiator,
    Responder,
}

/// One XX handshake in progress.
pub struct Handshake {
    state: HandshakeState,
    role: Role,
}

impl Handshake {
    fn build(local_static_secret: &[u8; 32], role: Role) -> Result<Handshake, NoiseError> {
        let params = PROTOCOL_NAME.parse().expect("valid noise params");
        let builder = Builder::new(params).local_private_key(local_static_secret)?;
        let state = match role {
            Role::Initiator => builder.build_initiator()?,
            Role::Responder => builder.build_responder()?,
        };
        Ok(Handshake { state, role })
    }

    /// Start as initiator; returns the handshake and message 1 (`-> e`).
    pub fn initiate(local_static_secret: &[u8; 32]) -> Result<(Handshake, Vec<u8>), NoiseError> {
        let mut hs = Handshake::build(local_static_secret, Role::Initiator)?;
        let msg = hs.write()?;
        Ok((hs, msg))
    }

    pub fn respond(local_static_secret: &[u8; 32]) -> Result<Handshake, NoiseError> {
        Handshake::build(local_static_secret, Role::Responder)
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn is_finished(&self) -> bool {
        self.state.is_handshake_finished()
    }

    /// Consume one inbound handshake message. Payloads are empty on the
    /// wire; anything carried is ignored.
    pub fn read(&mut self, message: &[u8]) -> Result<(), NoiseError> {
        if message.len() > MAX_HANDSHAKE_MESSAGE_SIZE {
            return Err(NoiseError::TooLarge);
        }
        if self.is_finished() {
            return Err(NoiseError::Complete);
        }
        let mut buf = vec![0u8; MAX_HANDSHAKE_MESSAGE_SIZE];
        self.state.read_message(message, &mut buf)?;
        Ok(())
    }

    /// Produce our next handshake message (empty payload).
    pub fn write(&mut self) -> Result<Vec<u8>, NoiseError> {
        if self.is_finished() {
            return Err(NoiseError::Complete);
        }
        let mut buf = vec![0u8; MAX_HANDSHAKE_MESSAGE_SIZE];
        let n = self.state.write_message(&[], &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Whether it is our turn to write.
    pub fn my_turn(&self) -> bool {
        self.state.is_my_turn()
    }

    /// Finish: check the remote static key belongs to `expected` (the peer
    /// ID is the first 8 bytes of its SHA-256) and switch to transport mode.
    pub fn into_transport(self, expected: PeerId) -> Result<Transport, NoiseError> {
        let remote: [u8; 32] = self
            .state
            .get_remote_static()
            .and_then(|k| k.try_into().ok())
            .ok_or(NoiseError::WrongPeer)?;
        if PeerId::from_noise_key(&remote) != expected {
            return Err(NoiseError::WrongPeer);
        }
        let state = self.state.into_stateless_transport_mode()?;
        Ok(Transport {
            state,
            remote_static: remote,
            send_nonce: 0,
            window: ReplayWindow::default(),
        })
    }
}

/// An established session: send and receive keys plus replay state.
pub struct Transport {
    state: StatelessTransportState,
    remote_static: [u8; 32],
    send_nonce: u64,
    window: ReplayWindow,
}

impl Transport {
    pub fn remote_static(&self) -> [u8; 32] {
        self.remote_static
    }

    /// `<nonce u32 BE><ciphertext+tag>`.
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, NoiseError> {
        if self.send_nonce > NONCE_LIMIT {
            return Err(NoiseError::NonceExhausted);
        }
        if plaintext.len() + TAG_LEN > MAX_NOISE_MESSAGE {
            return Err(NoiseError::TooLarge);
        }
        let nonce = self.send_nonce;
        let mut out = vec![0u8; NONCE_PREFIX + plaintext.len() + TAG_LEN];
        out[..NONCE_PREFIX].copy_from_slice(&(nonce as u32).to_be_bytes());
        let n = self
            .state
            .write_message(nonce, plaintext, &mut out[NONCE_PREFIX..])?;
        out.truncate(NONCE_PREFIX + n);
        self.send_nonce += 1;
        Ok(out)
    }

    pub fn decrypt(&mut self, data: &[u8]) -> Result<Vec<u8>, NoiseError> {
        if data.len() < NONCE_PREFIX + TAG_LEN {
            return Err(NoiseError::Short);
        }
        if data.len() > NONCE_PREFIX + MAX_NOISE_MESSAGE {
            return Err(NoiseError::TooLarge);
        }
        let nonce = u32::from_be_bytes(data[..NONCE_PREFIX].try_into().unwrap()) as u64;
        if !self.window.is_fresh(nonce) {
            return Err(NoiseError::Replay);
        }
        let body = &data[NONCE_PREFIX..];
        let mut out = vec![0u8; body.len()];
        let n = self.state.read_message(nonce, body, &mut out)?;
        out.truncate(n);
        // Only authenticated nonces move the window.
        self.window.mark(nonce);
        Ok(out)
    }
}

/// Sliding window over the last 1024 nonces (iOS `NoiseCipherState`).
#[derive(Default)]
struct ReplayWindow {
    highest: Option<u64>,
    bits: [u64; RING_WORDS as usize],
}

impl ReplayWindow {
    fn slot(n: u64) -> (usize, u64) {
        (((n / 64) % RING_WORDS) as usize, 1u64 << (n % 64))
    }

    fn is_fresh(&self, n: u64) -> bool {
        match self.highest {
            None => true,
            Some(h) if n > h => true,
            Some(h) if h - n >= REPLAY_WINDOW => false,
            Some(_) => {
                let (w, b) = Self::slot(n);
                self.bits[w] & b == 0
            }
        }
    }

    fn mark(&mut self, n: u64) {
        let h = match self.highest {
            None => {
                self.highest = Some(n);
                let (w, b) = Self::slot(n);
                self.bits[w] |= b;
                return;
            }
            Some(h) => h,
        };
        if n > h {
            // Clear the words that slide out of the window.
            let old_word = h / 64;
            let new_word = n / 64;
            let words = RING_WORDS;
            if new_word - old_word >= words {
                self.bits = [0; RING_WORDS as usize];
            } else {
                for w in old_word + 1..=new_word {
                    self.bits[(w % words) as usize] = 0;
                }
            }
            self.highest = Some(n);
        }
        let (w, b) = Self::slot(n);
        self.bits[w] |= b;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;

    fn pair() -> (Transport, Transport) {
        let a = Identity::generate();
        let b = Identity::generate();
        let (mut ia, m1) = Handshake::initiate(&a.noise_secret_bytes()).unwrap();
        assert_eq!(m1.len(), XX_INITIAL_MESSAGE_SIZE);
        let mut rb = Handshake::respond(&b.noise_secret_bytes()).unwrap();
        rb.read(&m1).unwrap();
        let m2 = rb.write().unwrap();
        ia.read(&m2).unwrap();
        let m3 = ia.write().unwrap();
        rb.read(&m3).unwrap();
        assert!(ia.is_finished() && rb.is_finished());
        (
            ia.into_transport(b.peer_id()).unwrap(),
            rb.into_transport(a.peer_id()).unwrap(),
        )
    }

    #[test]
    fn handshake_sizes_match_ios() {
        // e=32 | e,ee,s,es = 32+48+16 | s,se = 48+16
        let a = Identity::generate();
        let b = Identity::generate();
        let (mut ia, m1) = Handshake::initiate(&a.noise_secret_bytes()).unwrap();
        let mut rb = Handshake::respond(&b.noise_secret_bytes()).unwrap();
        rb.read(&m1).unwrap();
        let m2 = rb.write().unwrap();
        ia.read(&m2).unwrap();
        let m3 = ia.write().unwrap();
        assert_eq!((m1.len(), m2.len(), m3.len()), (32, 96, 64));
    }

    #[test]
    fn round_trip_with_nonce_prefix() {
        let (mut a, mut b) = pair();
        let c = a.encrypt(b"hola").unwrap();
        assert_eq!(&c[..4], &[0, 0, 0, 0]);
        assert_eq!(c.len(), 4 + 4 + 16);
        assert_eq!(b.decrypt(&c).unwrap(), b"hola");
        let c2 = b.encrypt(b"adios").unwrap();
        assert_eq!(a.decrypt(&c2).unwrap(), b"adios");
    }

    #[test]
    fn out_of_order_ok_replay_rejected() {
        let (mut a, mut b) = pair();
        let c0 = a.encrypt(b"0").unwrap();
        let c1 = a.encrypt(b"1").unwrap();
        assert_eq!(b.decrypt(&c1).unwrap(), b"1");
        assert_eq!(b.decrypt(&c0).unwrap(), b"0");
        assert_eq!(b.decrypt(&c0), Err(NoiseError::Replay));
        assert_eq!(b.decrypt(&c1), Err(NoiseError::Replay));
    }

    #[test]
    fn too_old_rejected() {
        let (mut a, mut b) = pair();
        let old = a.encrypt(b"old").unwrap();
        let mut last = Vec::new();
        for _ in 0..1100 {
            last = a.encrypt(b"x").unwrap();
        }
        b.decrypt(&last).unwrap();
        assert_eq!(b.decrypt(&old), Err(NoiseError::Replay));
    }

    #[test]
    fn oldest_nonces_in_window_stay_rejected() {
        // Found in review: with a 16-word ring, nonces 1..63 were accepted
        // again after 0..=1024 had been seen.
        let mut w = ReplayWindow::default();
        for n in 0..=1024 {
            assert!(w.is_fresh(n));
            w.mark(n);
        }
        for n in [1, 63, 64, 500, 1024] {
            assert!(!w.is_fresh(n), "nonce {n} replayed");
        }
        // Far ahead: everything old is out of the window.
        w.mark(10_000);
        assert!(!w.is_fresh(8_000));
        assert!(w.is_fresh(9_999));
    }

    #[test]
    fn tampered_does_not_move_window() {
        let (mut a, mut b) = pair();
        let c = a.encrypt(b"ok").unwrap();
        let mut bad = c.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(b.decrypt(&bad).is_err());
        assert_eq!(b.decrypt(&c).unwrap(), b"ok");
    }

    #[test]
    fn wrong_peer_id_rejected() {
        let a = Identity::generate();
        let b = Identity::generate();
        let other = Identity::generate();
        let (mut ia, m1) = Handshake::initiate(&a.noise_secret_bytes()).unwrap();
        let mut rb = Handshake::respond(&b.noise_secret_bytes()).unwrap();
        rb.read(&m1).unwrap();
        ia.read(&rb.write().unwrap()).unwrap();
        ia.write().unwrap();
        assert!(matches!(
            ia.into_transport(other.peer_id()),
            Err(NoiseError::WrongPeer)
        ));
    }
}
