//! Encrypted direct messages over the mesh: Noise XX sessions per peer,
//! typed payloads, delivery acks and a small outbox.
//!
//! Mirrors iOS `NoiseSessionManager` where it matters for interop: the peer
//! with the lower ID keeps the initiator role when both start at once, a
//! fresh message 1 replaces an established session, and stray handshake
//! bytes never tear down a working one.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use bitchat_proto::noise::{Handshake, Role, Transport, XX_INITIAL_MESSAGE_SIZE};
use bitchat_proto::private::{self, Payload};
use bitchat_proto::{MessageType, Packet, PeerId};
use rand::Rng;
use serde::Serialize;

use super::{Effect, Event, Mesh, Target, clean_message};

/// Give up on a handshake that stalls this long.
pub const HANDSHAKE_TIMEOUT_MS: u64 = 10_000;
/// Handshake attempts per queued batch before its messages fail.
pub const HANDSHAKE_ATTEMPTS: u8 = 3;
/// Queued private messages per peer (iOS keeps 100).
pub const OUTBOX_MAX: usize = 100;
/// Don't answer undecryptable traffic with a new handshake more often.
pub const RESYNC_COOLDOWN_MS: u64 = 5_000;
/// Handshakes in flight at once. Message 1 is unauthenticated and cheap to
/// spoof under many peer IDs, so the table is bounded; stalled entries time
/// out after [`HANDSHAKE_TIMEOUT_MS`].
pub const HANDSHAKES_MAX: usize = 32;
/// Message IDs remembered to drop duplicate deliveries.
pub const SEEN_DM_MAX: usize = 2_000;

#[derive(Clone, Copy, Debug, Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DmStatus {
    Sending,
    Sent,
    Delivered,
    Read,
    Failed,
}

#[derive(Clone, Debug, Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PrivateMessage {
    pub id: String,
    /// The other side of the conversation.
    pub peer_id: String,
    pub nickname: String,
    pub text: String,
    pub timestamp: u64,
    pub mine: bool,
}

// Few sessions live at once; boxing the handshake isn't worth the noise.
#[allow(clippy::large_enum_variant)]
pub(super) enum Session {
    Handshaking {
        hs: Handshake,
        started: u64,
        /// The session being replaced, still good for decrypting stragglers.
        previous: Option<Transport>,
    },
    Established(Transport),
}

#[derive(Default)]
pub(super) struct Dms {
    sessions: HashMap<PeerId, Session>,
    outbox: HashMap<PeerId, VecDeque<(String, String)>>,
    attempts: HashMap<PeerId, u8>,
    resync_at: HashMap<PeerId, u64>,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
}

fn uuid(rng: &mut impl Rng) -> String {
    let mut b: [u8; 16] = rng.r#gen();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = bitchat_proto::peer_id::hex(&b).to_uppercase();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

impl Mesh {
    /// A peer ID in hex, or the nickname of a known peer (unique match).
    pub fn resolve_peer(&self, name: &str) -> Option<PeerId> {
        let name = name.trim().trim_start_matches('@');
        if let Some(id) = PeerId::from_hex(name) {
            return Some(id);
        }
        let mut hits = self
            .peers
            .iter()
            .filter(|(_, p)| p.nickname.eq_ignore_ascii_case(name))
            .map(|(id, _)| *id);
        match (hits.next(), hits.next()) {
            (Some(id), None) => Some(id),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn has_session(&self, peer: PeerId) -> bool {
        matches!(self.dms.sessions.get(&peer), Some(Session::Established(_)))
    }

    fn directed(&self, ptype: MessageType, to: PeerId, payload: Vec<u8>, now: u64) -> Effect {
        let mut packet = Packet::new(ptype, self.my_id, payload);
        packet.recipient = Some(to);
        packet.timestamp = now;
        // Straight down a direct link when we have one, else flood.
        let target = self
            .peers
            .get(&to)
            .and_then(|p| p.links.iter().min().copied())
            .map_or(Target::All, Target::Link);
        Effect::Send {
            packet,
            target,
            delay: Duration::ZERO,
        }
    }

    fn nick_of(&self, peer: PeerId) -> String {
        self.peers
            .get(&peer)
            .map(|p| p.nickname.clone())
            .unwrap_or_else(|| format!("anon{}", &peer.hex()[..4]))
    }

    fn status(id: &str, peer: PeerId, status: DmStatus) -> Effect {
        Effect::Event(Event::DmStatus {
            id: id.to_owned(),
            peer_id: peer.hex(),
            status,
        })
    }

    /// Send a private message, starting a handshake if there's no session.
    pub fn send_private(
        &mut self,
        to: PeerId,
        text: &str,
        now: u64,
        rng: &mut impl Rng,
    ) -> Result<Vec<Effect>, &'static str> {
        let text = text.trim();
        if text.is_empty() {
            return Err("message is empty");
        }
        if text.len() > private::MAX_CONTENT_BYTES {
            return Err("private messages are limited to 255 bytes");
        }
        if to == self.my_id || to.is_broadcast() {
            return Err("not a peer");
        }
        let id = uuid(rng);
        let mut out = vec![Effect::Event(Event::Private(PrivateMessage {
            id: id.clone(),
            peer_id: to.hex(),
            nickname: self.nick_of(to),
            text: text.to_owned(),
            timestamp: now,
            mine: true,
        }))];
        if let Some(Session::Established(t)) = self.dms.sessions.get_mut(&to) {
            let payload = private::message(&id, text).ok_or("message too long")?;
            match t.encrypt(&payload) {
                Ok(ct) => {
                    out.push(self.directed(MessageType::NoiseEncrypted, to, ct, now));
                    out.push(Self::status(&id, to, DmStatus::Sent));
                    return Ok(out);
                }
                Err(e) => {
                    tracing::warn!("encrypting for {to}: {e}; rehandshaking");
                    self.dms.sessions.remove(&to);
                }
            }
        }
        let q = self.dms.outbox.entry(to).or_default();
        if q.len() >= OUTBOX_MAX {
            return Err("too many queued messages for this peer");
        }
        q.push_back((id.clone(), text.to_owned()));
        out.push(Self::status(&id, to, DmStatus::Sending));
        if !matches!(
            self.dms.sessions.get(&to),
            Some(Session::Handshaking { .. })
        ) {
            self.dms.attempts.insert(to, 1);
            self.initiate(to, now, &mut out);
        }
        Ok(out)
    }

    fn encrypt_to(&mut self, to: PeerId, payload: &[u8], now: u64) -> Option<Effect> {
        let Some(Session::Established(t)) = self.dms.sessions.get_mut(&to) else {
            return None;
        };
        let ct = t.encrypt(payload).ok()?;
        Some(self.directed(MessageType::NoiseEncrypted, to, ct, now))
    }

    fn initiate(&mut self, to: PeerId, now: u64, out: &mut Vec<Effect>) {
        let previous = match self.dms.sessions.remove(&to) {
            Some(Session::Established(t)) => Some(t),
            Some(Session::Handshaking { previous, .. }) => previous,
            None => None,
        };
        match Handshake::initiate(&self.me.noise_secret_bytes()) {
            Ok((hs, m1)) => {
                self.dms.sessions.insert(
                    to,
                    Session::Handshaking {
                        hs,
                        started: now,
                        previous,
                    },
                );
                tracing::info!("noise: initiating handshake with {to}");
                out.push(self.directed(MessageType::NoiseHandshake, to, m1, now));
            }
            Err(e) => tracing::warn!("starting handshake with {to}: {e}"),
        }
    }

    /// A `noiseHandshake` addressed to us.
    pub(super) fn on_handshake(&mut self, packet: &Packet, now: u64, out: &mut Vec<Effect>) {
        let from = packet.sender;
        let msg = &packet.payload;
        let fresh = msg.len() == XX_INITIAL_MESSAGE_SIZE;
        let state = self.dms.sessions.remove(&from);

        let (hs, previous) = match state {
            // Crossed initiations: the lower peer ID stays initiator.
            Some(Session::Handshaking {
                hs,
                started,
                previous,
            }) if fresh && hs.role() == Role::Initiator && self.my_id < from => {
                self.dms.sessions.insert(
                    from,
                    Session::Handshaking {
                        hs,
                        started,
                        previous,
                    },
                );
                return;
            }
            // A fresh message 1 (re)starts us as responder. Keep an
            // established session for decrypting until the new one is up.
            Some(Session::Handshaking { previous, .. }) if fresh => (None, previous),
            Some(Session::Established(t)) if fresh => (None, Some(t)),
            // Unauthenticated bytes never disturb a working session.
            Some(Session::Established(t)) => {
                self.dms.sessions.insert(from, Session::Established(t));
                return;
            }
            Some(Session::Handshaking { hs, previous, .. }) => (Some(hs), previous),
            None if fresh => (None, None),
            None => return,
        };
        let restore = |mesh: &mut Mesh, previous: Option<Transport>| {
            if let Some(t) = previous {
                mesh.dms.sessions.insert(from, Session::Established(t));
            }
        };
        let mut hs = match hs {
            Some(hs) => hs,
            None if self.handshakes_in_flight() >= HANDSHAKES_MAX => {
                tracing::debug!("handshake table full; ignoring initiation from {from}");
                return restore(self, previous);
            }
            None => match Handshake::respond(&self.me.noise_secret_bytes()) {
                Ok(r) => r,
                Err(_) => return restore(self, previous),
            },
        };
        let role = hs.role();
        tracing::debug!(
            "noise: handshake message ({} B) from {from} as {role:?}",
            msg.len()
        );
        if let Err(e) = hs.read(msg) {
            tracing::warn!("noise: bad handshake message from {from}: {e}");
            return restore(self, previous);
        }
        if !hs.is_finished() && hs.my_turn() {
            match hs.write() {
                Ok(reply) => out.push(self.directed(MessageType::NoiseHandshake, from, reply, now)),
                Err(_) => return restore(self, previous),
            }
        }
        if !hs.is_finished() {
            self.dms.sessions.insert(
                from,
                Session::Handshaking {
                    hs,
                    started: now,
                    previous,
                },
            );
            return;
        }
        match hs.into_transport(from) {
            Ok(t) => {
                // The key must also match what the peer announced.
                if self
                    .peers
                    .get(&from)
                    .is_some_and(|p| p.noise_key != t.remote_static())
                {
                    tracing::warn!("handshake key for {from} differs from its announce");
                    return restore(self, previous);
                }
                tracing::info!("noise: session established with {from} ({:?})", role);
                self.dms.sessions.insert(from, Session::Established(t));
                self.dms.attempts.remove(&from);
                self.flush_outbox(from, now, out);
            }
            Err(e) => {
                tracing::warn!("handshake with {from} failed: {e}");
                restore(self, previous);
            }
        }
    }

    fn handshakes_in_flight(&self) -> usize {
        self.dms
            .sessions
            .values()
            .filter(|s| matches!(s, Session::Handshaking { .. }))
            .count()
    }

    fn flush_outbox(&mut self, to: PeerId, now: u64, out: &mut Vec<Effect>) {
        let Some(queue) = self.dms.outbox.remove(&to) else {
            return;
        };
        for (id, text) in queue {
            let sent = private::message(&id, &text).and_then(|p| self.encrypt_to(to, &p, now));
            match sent {
                Some(fx) => {
                    out.push(fx);
                    out.push(Self::status(&id, to, DmStatus::Sent));
                }
                None => out.push(Self::status(&id, to, DmStatus::Failed)),
            }
        }
    }

    /// A `noiseEncrypted` addressed to us.
    pub(super) fn on_encrypted(&mut self, packet: &Packet, now: u64, out: &mut Vec<Effect>) {
        let from = packet.sender;
        let plain = match self.dms.sessions.get_mut(&from) {
            Some(Session::Established(t)) => t.decrypt(&packet.payload).ok(),
            Some(Session::Handshaking {
                previous: Some(t), ..
            }) => t.decrypt(&packet.payload).ok(),
            _ => None,
        };
        let Some(plain) = plain else {
            // They think we share a session and we don't: start over, slowly.
            let idle = !matches!(
                self.dms.sessions.get(&from),
                Some(Session::Handshaking { .. })
            );
            let cooled = self
                .dms
                .resync_at
                .get(&from)
                .is_none_or(|at| now.saturating_sub(*at) >= RESYNC_COOLDOWN_MS);
            if idle && cooled {
                self.dms.resync_at.insert(from, now);
                self.initiate(from, now, out);
            }
            return;
        };
        match private::decode(&plain) {
            Some(Payload::Message { id, content }) => {
                if let Some(ack) = self.encrypt_to(from, &private::delivered(&id), now) {
                    out.push(ack);
                }
                if !self.remember_dm(&id) {
                    return;
                }
                self.touch(from, now);
                out.push(Effect::Event(Event::Private(PrivateMessage {
                    id,
                    peer_id: from.hex(),
                    nickname: self.nick_of(from),
                    text: clean_message(&content),
                    timestamp: packet.timestamp.min(now),
                    mine: false,
                })));
            }
            Some(Payload::Delivered(id)) => out.push(Self::status(&id, from, DmStatus::Delivered)),
            Some(Payload::Read(id)) => out.push(Self::status(&id, from, DmStatus::Read)),
            Some(Payload::Other(t)) => {
                tracing::debug!("ignoring noise payload 0x{t:02x} from {from}")
            }
            None => tracing::debug!("malformed noise payload from {from}"),
        }
    }

    fn remember_dm(&mut self, id: &str) -> bool {
        if !self.dms.seen.insert(id.to_owned()) {
            return false;
        }
        self.dms.seen_order.push_back(id.to_owned());
        if self.dms.seen_order.len() > SEEN_DM_MAX
            && let Some(old) = self.dms.seen_order.pop_front()
        {
            self.dms.seen.remove(&old);
        }
        true
    }

    /// Handshake timeouts and retries.
    pub(super) fn tick_dms(&mut self, now: u64, out: &mut Vec<Effect>) {
        let stalled: Vec<PeerId> = self
            .dms
            .sessions
            .iter()
            .filter_map(|(id, s)| match s {
                Session::Handshaking { started, .. }
                    if now.saturating_sub(*started) > HANDSHAKE_TIMEOUT_MS =>
                {
                    Some(*id)
                }
                _ => None,
            })
            .collect();
        for peer in stalled {
            let Some(Session::Handshaking { previous, .. }) = self.dms.sessions.remove(&peer)
            else {
                continue;
            };
            if let Some(t) = previous {
                self.dms.sessions.insert(peer, Session::Established(t));
            }
            if !self.dms.outbox.contains_key(&peer) {
                continue;
            }
            let tries = self.dms.attempts.entry(peer).or_insert(1);
            if *tries < HANDSHAKE_ATTEMPTS {
                *tries += 1;
                self.initiate(peer, now, out);
            } else {
                self.dms.attempts.remove(&peer);
                for (id, _) in self.dms.outbox.remove(&peer).unwrap_or_default() {
                    out.push(Self::status(&id, peer, DmStatus::Failed));
                }
            }
        }
        self.dms
            .resync_at
            .retain(|_, at| now.saturating_sub(*at) < RESYNC_COOLDOWN_MS);
    }

    /// Forget a peer's session (panic, forget, or a leave).
    pub(super) fn drop_session(&mut self, peer: PeerId) {
        self.dms.sessions.remove(&peer);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests_support::*;
    use super::*;

    fn private_msgs(fx: &[Effect]) -> Vec<&PrivateMessage> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Event(Event::Private(m)) => Some(m),
                _ => None,
            })
            .collect()
    }

    fn statuses(fx: &[Effect]) -> Vec<DmStatus> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Event(Event::DmStatus { status, .. }) => Some(*status),
                _ => None,
            })
            .collect()
    }

    /// Deliver every directed send from one side to the other until quiet.
    fn pump(
        a: &mut Mesh,
        b: &mut Mesh,
        first: Vec<Effect>,
        now: u64,
    ) -> (Vec<Effect>, Vec<Effect>) {
        let (mut at_a, mut at_b) = (Vec::new(), Vec::new());
        let mut to_b = first;
        for _ in 0..10 {
            let fx_b = deliver(&to_b, b, 2, now);
            let fx_a = deliver(&fx_b, a, 1, now);
            at_b.extend(fx_b);
            let done = !fx_a.iter().any(|e| matches!(e, Effect::Send { .. }));
            to_b = fx_a;
            at_a.extend(to_b.iter().filter_map(|e| match e {
                Effect::Event(ev) => Some(Effect::Event(ev.clone())),
                _ => None,
            }));
            if done {
                break;
            }
        }
        (at_a, at_b)
    }

    #[test]
    fn dm_handshakes_then_delivers_and_acks() {
        let (mut a, mut b) = linked_pair();
        let fx = a
            .send_private(b.peer_id(), "hola b", NOW, &mut rng())
            .unwrap();
        assert_eq!(statuses(&fx), vec![DmStatus::Sending]);
        let (at_a, at_b) = pump(&mut a, &mut b, fx, NOW);
        let got = private_msgs(&at_b);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "hola b");
        assert!(!got[0].mine);
        assert!(a.has_session(b.peer_id()) && b.has_session(a.peer_id()));
        assert!(statuses(&at_a).contains(&DmStatus::Delivered));

        // Second message goes straight out on the session.
        let fx = b
            .send_private(a.peer_id(), "hola a", NOW, &mut rng())
            .unwrap();
        assert_eq!(statuses(&fx), vec![DmStatus::Sent]);
        let at_a = deliver(&fx, &mut a, 1, NOW);
        assert_eq!(private_msgs(&at_a)[0].text, "hola a");
    }

    #[test]
    fn crossed_handshakes_converge() {
        let (mut a, mut b) = linked_pair();
        let fa = a
            .send_private(b.peer_id(), "from a", NOW, &mut rng())
            .unwrap();
        let fb = b
            .send_private(a.peer_id(), "from b", NOW, &mut rng())
            .unwrap();
        // Both message 1s cross on the air.
        let mut at_a = deliver(&fb, &mut a, 1, NOW);
        let mut at_b = deliver(&fa, &mut b, 2, NOW);
        for _ in 0..6 {
            let next_b = deliver(&at_a, &mut b, 2, NOW);
            let next_a = deliver(&at_b, &mut a, 1, NOW);
            at_a = next_a;
            at_b = next_b;
            for m in private_msgs(&at_a).into_iter().chain(private_msgs(&at_b)) {
                assert!(!m.mine);
            }
        }
        assert!(a.has_session(b.peer_id()) && b.has_session(a.peer_id()));
    }

    #[test]
    fn duplicate_ciphertext_shown_once_and_not_relayed() {
        let (mut a, mut b) = linked_pair();
        let fx = a.send_private(b.peer_id(), "uno", NOW, &mut rng()).unwrap();
        pump(&mut a, &mut b, fx, NOW);
        let fx = a.send_private(b.peer_id(), "dos", NOW, &mut rng()).unwrap();
        let first = deliver(&fx, &mut b, 2, NOW);
        assert_eq!(private_msgs(&first).len(), 1);
        // Addressed to us: never flooded onward.
        assert!(!first.iter().any(|e| matches!(
            e,
            Effect::Send { packet, .. } if packet.ptype == MessageType::NoiseEncrypted as u8
                && packet.recipient != Some(a.peer_id())
        )));
        let again = deliver(&fx, &mut b, 2, NOW);
        assert!(private_msgs(&again).is_empty());
    }

    #[test]
    fn stalled_handshake_fails_after_retries() {
        let (mut a, b) = linked_pair();
        let fx = a
            .send_private(b.peer_id(), "nadie", NOW, &mut rng())
            .unwrap();
        assert_eq!(statuses(&fx), vec![DmStatus::Sending]);
        let mut now = NOW;
        let mut failed = false;
        for _ in 0..5 {
            now += HANDSHAKE_TIMEOUT_MS + 1;
            let fx = a.tick(now, &mut rng());
            failed |= statuses(&fx).contains(&DmStatus::Failed);
        }
        assert!(failed);
    }

    #[test]
    fn garbage_does_not_break_a_session() {
        let (mut a, mut b) = linked_pair();
        let fx = a.send_private(b.peer_id(), "x", NOW, &mut rng()).unwrap();
        pump(&mut a, &mut b, fx, NOW);
        let mut junk = Packet::new(MessageType::NoiseHandshake, a.peer_id(), vec![7; 64]);
        junk.recipient = Some(b.peer_id());
        junk.timestamp = NOW;
        let fx = vec![Effect::Send {
            packet: junk,
            target: Target::All,
            delay: Duration::ZERO,
        }];
        deliver(&fx, &mut b, 2, NOW);
        assert!(b.has_session(a.peer_id()));
        let fx = a
            .send_private(b.peer_id(), "sigue", NOW, &mut rng())
            .unwrap();
        assert_eq!(private_msgs(&deliver(&fx, &mut b, 2, NOW))[0].text, "sigue");
    }

    #[test]
    fn spoofed_initiations_are_bounded() {
        let (_, mut b) = linked_pair();
        for _ in 0..(HANDSHAKES_MAX + 20) {
            let liar = Identity::generate();
            let (_, m1) = Handshake::initiate(&liar.noise_secret_bytes()).unwrap();
            let mut p = Packet::new(MessageType::NoiseHandshake, liar.peer_id(), m1);
            p.recipient = Some(b.peer_id());
            p.timestamp = NOW;
            b.on_frame(2, &wire(&p), NOW, &mut rng());
        }
        assert_eq!(b.handshakes_in_flight(), HANDSHAKES_MAX);
        // They expire, freeing room for real peers.
        b.tick(NOW + HANDSHAKE_TIMEOUT_MS + 1, &mut rng());
        assert_eq!(b.handshakes_in_flight(), 0);
    }

    #[test]
    fn limits() {
        let (mut a, b) = linked_pair();
        assert!(
            a.send_private(b.peer_id(), &"a".repeat(256), NOW, &mut rng())
                .is_err()
        );
        assert!(a.send_private(b.peer_id(), "  ", NOW, &mut rng()).is_err());
        assert!(a.send_private(a.peer_id(), "me", NOW, &mut rng()).is_err());
        let id = uuid(&mut rng());
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
    }
}
