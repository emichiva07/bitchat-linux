//! Encrypted direct messages over the mesh: Noise XX sessions per peer,
//! typed payloads, delivery acks and a resend queue.
//!
//! Mirrors iOS `NoiseSessionManager` / `BLENoisePacketHandler` where it
//! matters for interop: the peer with the lower ID keeps the initiator role
//! when both start at once, a fresh message 1 replaces an established
//! session (whose keys keep working until the new one authenticates), stray
//! handshake bytes and undecryptable ciphertext never tear down a working
//! session, and ciphertext that beats message 3 over the air is held briefly.
//!
//! Every message we send stays queued until the peer acknowledges it. A peer
//! that restarted has lost its session but we haven't, and Android never
//! repairs that on its own, so a missing ack triggers a fresh handshake and a
//! resend (receivers drop duplicates by message ID).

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
/// Handshake attempts before queued messages fail.
pub const HANDSHAKE_ATTEMPTS: u8 = 3;
/// A sent message with no delivery ack after this long triggers a fresh
/// handshake and a resend. Each round waits one step longer (15, 30, 45 s),
/// so the retries outlast iOS's 60 s rollback cooldown and slow multi-hop
/// acks aren't mistaken for loss.
pub const ACK_TIMEOUT_MS: u64 = 15_000;
/// Resend rounds (each after a fresh handshake) before a message fails.
pub const RESEND_ROUNDS: u8 = 3;
/// Handshake messages a peer may receive from us per minute. iOS checks
/// every incoming handshake message against 10 per peer, so an initiation
/// costs 2 (message 1 and 3) and a response costs 1 (message 2).
pub const HANDSHAKES_PER_PEER_MINUTE: usize = 10;
/// Handshakes others may start with us per minute in total (iOS: 30).
/// Our own initiations only obey the per-peer limit, so strangers can't use
/// up the budget we need to reach real peers.
pub const RESPONSES_PER_MINUTE: usize = 30;
/// Established sessions kept; beyond it, sessions with strangers go first.
pub const SESSIONS_MAX: usize = 400;
/// Delivered acks kept per peer to resend after a re-handshake.
pub const PENDING_ACKS_MAX: usize = 32;
/// Queued private messages per peer (iOS keeps 100).
pub const OUTBOX_MAX: usize = 100;
/// Don't answer a sessionless peer's ciphertext with a handshake more often.
pub const RESYNC_COOLDOWN_MS: u64 = 5_000;
/// An unauthenticated message 1 may replace an established session at most
/// this often (iOS allows 10 handshake messages per peer per minute).
pub const REKEY_COOLDOWN_MS: u64 = 5_000;
/// Handshakes others start with us, in flight at once. Message 1 is
/// unauthenticated and cheap to spoof under many peer IDs, so these are
/// bounded; stalled entries time out after [`HANDSHAKE_TIMEOUT_MS`]. Our own
/// initiations don't count: a flood of strangers can't stop us from sending.
pub const HANDSHAKES_MAX: usize = 32;
/// Ciphertext held per peer while its handshake completes (iOS: 4 for 20 s).
pub const EARLY_MAX: usize = 4;
pub const EARLY_MS: u64 = 20_000;
/// Message IDs remembered to drop duplicate deliveries.
pub const SEEN_DM_MAX: usize = 2_000;
/// Private messages and statuses kept for UI snapshots.
pub const DM_LOG_MAX: usize = 500;

/// Android sends favorite toggles as ordinary private messages
/// (`FavoriteControlMessage.kt`); they are control traffic, not chat.
const CONTROL_PREFIXES: [&str; 2] = ["[FAVORITED]", "[UNFAVORITED]"];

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
        /// The session being replaced: still decrypts stragglers, and while
        /// the peer re-handshakes with us it still encrypts (an
        /// unauthenticated message 1 must not be able to mute us).
        previous: Option<Transport>,
    },
    Established(Transport),
}

struct Pending {
    id: String,
    text: String,
    /// When it last went out; `None` while waiting for a session.
    sent_at: Option<u64>,
    /// Resend rounds used (reset whenever the peer acknowledges anything).
    rounds: u8,
}

#[derive(Default)]
pub(super) struct Dms {
    sessions: HashMap<PeerId, Session>,
    pending: HashMap<PeerId, VecDeque<Pending>>,
    attempts: HashMap<PeerId, u8>,
    /// We gave up our initiator role to their message 1 (maybe forged): the
    /// attempt it cost doesn't count against the budget.
    yielded: HashSet<PeerId>,
    hs_sent: HashMap<PeerId, VecDeque<u64>>,
    hs_global: VecDeque<u64>,
    /// Acks we sent under keys the peer may already have dropped.
    pending_acks: HashMap<PeerId, Vec<String>>,
    resync_at: HashMap<PeerId, u64>,
    rekey_at: HashMap<PeerId, u64>,
    early: HashMap<PeerId, VecDeque<(Packet, u64)>>,
    seen: HashSet<String>,
    seen_order: VecDeque<String>,
    /// Who each of our messages went to: receipts count only from them.
    sent_to: HashMap<String, PeerId>,
    sent_order: VecDeque<String>,
    log: VecDeque<PrivateMessage>,
    status: HashMap<String, DmStatus>,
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

    /// Recent private messages and the delivery state of ours, for UIs that
    /// rebuild from a snapshot.
    pub fn private_log(&self) -> (Vec<PrivateMessage>, Vec<(String, DmStatus)>) {
        let status = self
            .dms
            .status
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        (self.dms.log.iter().cloned().collect(), status)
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

    fn status(&mut self, id: &str, peer: PeerId, status: DmStatus) -> Effect {
        self.dms.status.insert(id.to_owned(), status);
        Effect::Event(Event::DmStatus {
            id: id.to_owned(),
            peer_id: peer.hex(),
            status,
        })
    }

    fn log_dm(&mut self, msg: PrivateMessage) -> Effect {
        self.dms.log.push_back(msg.clone());
        if self.dms.log.len() > DM_LOG_MAX
            && let Some(old) = self.dms.log.pop_front()
        {
            self.dms.status.remove(&old.id);
        }
        Effect::Event(Event::Private(msg))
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
        if self
            .dms
            .pending
            .get(&to)
            .is_some_and(|q| q.len() >= OUTBOX_MAX)
        {
            return Err("too many unconfirmed messages for this peer");
        }
        let id = uuid(rng);
        self.dms.sent_to.insert(id.clone(), to);
        self.dms.sent_order.push_back(id.clone());
        if self.dms.sent_order.len() > SEEN_DM_MAX
            && let Some(old) = self.dms.sent_order.pop_front()
        {
            self.dms.sent_to.remove(&old);
        }
        let msg = PrivateMessage {
            id: id.clone(),
            peer_id: to.hex(),
            nickname: self.nick_of(to),
            text: text.to_owned(),
            timestamp: now,
            mine: true,
        };
        let mut out = vec![self.log_dm(msg)];
        out.push(self.status(&id, to, DmStatus::Sending));
        self.dms.pending.entry(to).or_default().push_back(Pending {
            id,
            text: text.to_owned(),
            sent_at: None,
            rounds: 0,
        });
        if self.sending_transport(to).is_some() {
            self.pump(to, now, &mut out);
        } else if !matches!(
            self.dms.sessions.get(&to),
            Some(Session::Handshaking { .. })
        ) {
            self.dms.attempts.insert(to, 1);
            self.initiate(to, now, &mut out);
        }
        Ok(out)
    }

    /// Keys we may encrypt with now: an established session, or the old one
    /// while the peer re-handshakes with us.
    fn sending_transport(&mut self, to: PeerId) -> Option<&mut Transport> {
        match self.dms.sessions.get_mut(&to)? {
            Session::Established(t) => Some(t),
            Session::Handshaking {
                hs,
                previous: Some(t),
                ..
            } if hs.role() == Role::Responder => Some(t),
            Session::Handshaking { .. } => None,
        }
    }

    fn encrypt_to(&mut self, to: PeerId, payload: &[u8], now: u64) -> Option<Effect> {
        let ct = self.sending_transport(to)?.encrypt(payload).ok()?;
        Some(self.directed(MessageType::NoiseEncrypted, to, ct, now))
    }

    /// Send every queued message for `to` that hasn't gone out yet.
    fn pump(&mut self, to: PeerId, now: u64, out: &mut Vec<Effect>) {
        let unsent: Vec<(String, String)> = self
            .dms
            .pending
            .get(&to)
            .into_iter()
            .flatten()
            .filter(|p| p.sent_at.is_none())
            .map(|p| (p.id.clone(), p.text.clone()))
            .collect();
        for (id, text) in unsent {
            let Some(fx) = private::message(&id, &text).and_then(|p| self.encrypt_to(to, &p, now))
            else {
                break;
            };
            out.push(fx);
            if let Some(p) = self
                .dms
                .pending
                .get_mut(&to)
                .and_then(|q| q.iter_mut().find(|p| p.id == id))
            {
                p.sent_at = Some(now);
            }
            if self.dms.status.get(&id) == Some(&DmStatus::Sending) {
                out.push(self.status(&id, to, DmStatus::Sent));
            }
        }
    }

    /// Start a handshake as initiator. False if the table is full.
    fn initiate(&mut self, to: PeerId, now: u64, out: &mut Vec<Effect>) -> bool {
        if !self.handshake_allowed(to, now, false) {
            tracing::debug!("handshake rate limit; not initiating with {to}");
            return false;
        }
        let (hs, m1) = match Handshake::initiate(&self.me.noise_secret_bytes()) {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!("starting handshake with {to}: {e}");
                return false;
            }
        };
        let previous = match self.dms.sessions.remove(&to) {
            Some(Session::Established(t)) => Some(t),
            Some(Session::Handshaking { previous, .. }) => previous,
            None => None,
        };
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
        true
    }

    /// A `noiseHandshake` addressed to us.
    pub(super) fn on_handshake(&mut self, packet: &Packet, now: u64, out: &mut Vec<Effect>) {
        let from = packet.sender;
        let msg = &packet.payload;
        let fresh = msg.len() == XX_INITIAL_MESSAGE_SIZE;
        if fresh
            && matches!(self.dms.sessions.get(&from), Some(Session::Established(_)))
            && self
                .dms
                .rekey_at
                .get(&from)
                .is_some_and(|at| now.saturating_sub(*at) < REKEY_COOLDOWN_MS)
        {
            tracing::debug!("noise: ignoring rapid re-initiation from {from}");
            return;
        }
        let state = self.dms.sessions.remove(&from);

        // (handshake to continue, session it replaces, when this attempt began)
        let (hs, previous, started) = match state {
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
            // A fresh message 1 (re)starts us as responder. The stall timer
            // keeps running: repeated message 1s can't hold a session hostage.
            Some(Session::Handshaking {
                hs,
                previous,
                started,
            }) if fresh => {
                if hs.role() == Role::Initiator {
                    self.dms.yielded.insert(from);
                }
                (None, previous, started)
            }
            Some(Session::Established(t)) if fresh => {
                self.dms.rekey_at.insert(from, now);
                (None, Some(t), now)
            }
            // Unauthenticated bytes never disturb a working session.
            Some(Session::Established(t)) => {
                self.dms.sessions.insert(from, Session::Established(t));
                return;
            }
            Some(Session::Handshaking {
                hs,
                previous,
                started,
            }) => (Some(hs), previous, started),
            None if fresh => (None, None, now),
            None => return,
        };
        let restore = |mesh: &mut Mesh, previous: Option<Transport>| {
            if let Some(t) = previous {
                mesh.dms.sessions.insert(from, Session::Established(t));
            }
        };
        let mut hs = match hs {
            Some(hs) => hs,
            None if previous.is_none() && self.handshakes_in_flight() >= HANDSHAKES_MAX => {
                tracing::debug!("handshake table full; ignoring initiation from {from}");
                return;
            }
            None if !self.handshake_allowed(from, now, true) => {
                tracing::debug!("handshake rate limit; ignoring initiation from {from}");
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
                    started,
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
                if previous.is_none() && !self.room_for_session() {
                    tracing::warn!("session table full; dropping handshake with {from}");
                    return;
                }
                tracing::info!("noise: session established with {from} ({role:?})");
                self.dms.sessions.insert(from, Session::Established(t));
                self.dms.attempts.remove(&from);
                self.dms.yielded.remove(&from);
                for id in self.dms.pending_acks.remove(&from).unwrap_or_default() {
                    if let Some(ack) = self.encrypt_to(from, &private::delivered(&id), now) {
                        out.push(ack);
                    }
                }
                // Fresh keys: whatever wasn't acknowledged may never have been
                // readable on the other side. Send it all again.
                if let Some(q) = self.dms.pending.get_mut(&from) {
                    for p in q.iter_mut() {
                        p.sent_at = None;
                    }
                }
                self.pump(from, now, out);
                // Ciphertext that overtook message 3.
                for (early, _) in self.dms.early.remove(&from).unwrap_or_default() {
                    self.on_encrypted(&early, now, out);
                }
            }
            Err(e) => {
                tracing::warn!("handshake with {from} failed: {e}");
                restore(self, previous);
            }
        }
    }

    /// Handshakes others started with us that haven't finished.
    fn handshakes_in_flight(&self) -> usize {
        self.dms
            .sessions
            .values()
            .filter(
                |s| matches!(s, Session::Handshaking { hs, .. } if hs.role() == Role::Responder),
            )
            .count()
    }

    /// Sliding-window limit on handshakes (per peer; responses also in
    /// total); records the handshake when allowed.
    fn handshake_allowed(&mut self, peer: PeerId, now: u64, responding: bool) -> bool {
        let fresh = |q: &mut VecDeque<u64>| {
            while q
                .front()
                .is_some_and(|at| now.saturating_sub(*at) >= 60_000)
            {
                q.pop_front();
            }
        };
        fresh(&mut self.dms.hs_global);
        if responding && self.dms.hs_global.len() >= RESPONSES_PER_MINUTE {
            return false;
        }
        let q = self.dms.hs_sent.entry(peer).or_default();
        fresh(q);
        let cost = if responding { 1 } else { 2 };
        if q.len() + cost > HANDSHAKES_PER_PEER_MINUTE {
            return false;
        }
        q.extend(std::iter::repeat_n(now, cost));
        if responding {
            self.dms.hs_global.push_back(now);
        }
        true
    }

    fn established_count(&self) -> usize {
        self.dms
            .sessions
            .values()
            .filter(|s| matches!(s, Session::Established(_)))
            .count()
    }

    /// Make room for one more established session, evicting a stranger's
    /// (not a current peer, nothing queued for it) if needed.
    fn room_for_session(&mut self) -> bool {
        if self.established_count() < SESSIONS_MAX {
            return true;
        }
        let victim = self.dms.sessions.iter().find_map(|(id, s)| {
            (matches!(s, Session::Established(_))
                && !self.peers.contains_key(id)
                && !self.dms.pending.contains_key(id))
            .then_some(*id)
        });
        match victim {
            Some(id) => {
                self.dms.sessions.remove(&id);
                true
            }
            None => false,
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
            match self.dms.sessions.get(&from) {
                // Forged, replayed or stale: drop it, keep the keys (iOS
                // drops authentication and replay failures the same way).
                Some(Session::Established(_)) => {}
                // May have overtaken the handshake's last message: hold it.
                Some(Session::Handshaking { .. }) => {
                    let q = self.dms.early.entry(from).or_default();
                    if q.len() < EARLY_MAX {
                        q.push_back((packet.clone(), now));
                    }
                }
                // They think we share a session and we don't: start one,
                // slowly, and only with peers we know.
                None => {
                    let cooled = self
                        .dms
                        .resync_at
                        .get(&from)
                        .is_none_or(|at| now.saturating_sub(*at) >= RESYNC_COOLDOWN_MS);
                    if cooled && self.peers.contains_key(&from) {
                        self.dms.resync_at.insert(from, now);
                        self.initiate(from, now, out);
                    }
                }
            }
            return;
        };
        match private::decode(&plain) {
            Some(Payload::Message { id, content }) => {
                if let Some(ack) = self.encrypt_to(from, &private::delivered(&id), now) {
                    out.push(ack);
                }
                // Sent under the old keys while they re-handshake with us: if
                // they already dropped those keys, send it again afterwards.
                if matches!(
                    self.dms.sessions.get(&from),
                    Some(Session::Handshaking { .. })
                ) {
                    let q = self.dms.pending_acks.entry(from).or_default();
                    if q.len() < PENDING_ACKS_MAX {
                        q.push(id.clone());
                    }
                }
                if !self.remember_dm(&id) {
                    return;
                }
                self.touch(from, now);
                let trimmed = content.trim_start();
                if CONTROL_PREFIXES.iter().any(|p| trimmed.starts_with(p)) {
                    tracing::debug!("favorite notice from {from}");
                    return;
                }
                let msg = PrivateMessage {
                    id,
                    peer_id: from.hex(),
                    nickname: self.nick_of(from),
                    text: clean_message(&content),
                    timestamp: packet.timestamp.min(now),
                    mine: false,
                };
                out.push(self.log_dm(msg));
            }
            Some(Payload::Delivered(id)) => self.on_receipt(from, &id, DmStatus::Delivered, out),
            Some(Payload::Read(id)) => self.on_receipt(from, &id, DmStatus::Read, out),
            Some(Payload::Other(t)) => {
                tracing::debug!("ignoring noise payload 0x{t:02x} from {from}")
            }
            None => tracing::debug!("malformed noise payload from {from}"),
        }
    }

    fn on_receipt(&mut self, from: PeerId, id: &str, status: DmStatus, out: &mut Vec<Effect>) {
        if self.dms.sent_to.get(id) != Some(&from) {
            tracing::debug!("ignoring receipt from {from} for a message not sent to it");
            return;
        }
        if let Some(q) = self.dms.pending.get_mut(&from) {
            q.retain(|p| p.id != id);
            // The session works: nothing else queued is lost yet.
            for p in q.iter_mut() {
                p.rounds = 0;
            }
            if q.is_empty() {
                self.dms.pending.remove(&from);
            }
        }
        // Only track statuses for messages still in the log.
        if !self.dms.status.contains_key(id) {
            return;
        }
        let current = self.dms.status.get(id).copied();
        let rank = |s: Option<DmStatus>| match s {
            Some(DmStatus::Read) => 3,
            Some(DmStatus::Delivered) => 2,
            _ => 1,
        };
        if rank(Some(status)) > rank(current) {
            out.push(self.status(id, from, status));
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

    fn fail_pending(&mut self, peer: PeerId, out: &mut Vec<Effect>) {
        self.dms.attempts.remove(&peer);
        self.dms.yielded.remove(&peer);
        for p in self.dms.pending.remove(&peer).unwrap_or_default() {
            out.push(self.status(&p.id, peer, DmStatus::Failed));
        }
    }

    /// Retry a handshake for `peer`'s queue, or fail it when out of attempts.
    fn retry_handshake(&mut self, peer: PeerId, now: u64, out: &mut Vec<Effect>) {
        // An attempt we abandoned to their (possibly forged) message 1
        // doesn't count.
        let free = self.dms.yielded.remove(&peer);
        let tries = self.dms.attempts.get(&peer).copied().unwrap_or(0);
        if tries >= HANDSHAKE_ATTEMPTS {
            self.fail_pending(peer, out);
            return;
        }
        // Rate-limited: try again next tick without spending an attempt.
        if self.initiate(peer, now, out) && !free {
            self.dms.attempts.insert(peer, tries + 1);
        }
    }

    /// Handshake timeouts, ack timeouts and retries.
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
            self.dms.early.remove(&peer);
            if let Some(t) = previous {
                self.dms.sessions.insert(peer, Session::Established(t));
            }
        }

        let queued: Vec<PeerId> = self.dms.pending.keys().copied().collect();
        for peer in queued {
            match self.dms.sessions.get(&peer) {
                Some(Session::Handshaking { .. }) => {}
                // Keys but no ack in time: the peer may have lost its session.
                Some(Session::Established(_)) => {
                    self.pump(peer, now, out);
                    let mut failed = Vec::new();
                    let mut rehandshake = false;
                    for p in self.dms.pending.get_mut(&peer).into_iter().flatten() {
                        match p.sent_at {
                            // Couldn't encrypt on this session at all.
                            None => rehandshake = true,
                            Some(at)
                                if now.saturating_sub(at)
                                    > ACK_TIMEOUT_MS * (1 + p.rounds as u64) =>
                            {
                                p.rounds += 1;
                                // Restart this round's clock either way.
                                p.sent_at = Some(now);
                                if p.rounds > RESEND_ROUNDS {
                                    failed.push(p.id.clone());
                                } else {
                                    rehandshake = true;
                                }
                            }
                            Some(_) => {}
                        }
                    }
                    if !failed.is_empty()
                        && let Some(q) = self.dms.pending.get_mut(&peer)
                    {
                        q.retain(|p| !failed.contains(&p.id));
                        if q.is_empty() {
                            self.dms.pending.remove(&peer);
                        }
                    }
                    for id in failed {
                        out.push(self.status(&id, peer, DmStatus::Failed));
                    }
                    if rehandshake {
                        self.dms.attempts.insert(peer, 0);
                        self.retry_handshake(peer, now, out);
                    }
                }
                // No session at all (timed out, forgotten, or never made).
                None => self.retry_handshake(peer, now, out),
            }
        }

        self.dms.early.retain(|_, q| {
            q.retain(|(_, at)| now.saturating_sub(*at) < EARLY_MS);
            !q.is_empty()
        });
        self.dms
            .resync_at
            .retain(|_, at| now.saturating_sub(*at) < RESYNC_COOLDOWN_MS);
        self.dms
            .rekey_at
            .retain(|_, at| now.saturating_sub(*at) < REKEY_COOLDOWN_MS);
        self.dms
            .hs_sent
            .retain(|_, q| q.back().is_some_and(|at| now.saturating_sub(*at) < 60_000));
        let sessions = &self.dms.sessions;
        self.dms
            .pending_acks
            .retain(|id, _| matches!(sessions.get(id), Some(Session::Handshaking { .. })));
        self.dms
            .yielded
            .retain(|id| sessions.contains_key(id) || self.dms.pending.contains_key(id));
    }

    /// Forget a peer's session (forget, or a leave). Queued messages to it
    /// fail on the next tick if it can't be reached again.
    pub(super) fn drop_session(&mut self, peer: PeerId) {
        self.dms.sessions.remove(&peer);
        self.dms.early.remove(&peer);
        self.dms.pending_acks.remove(&peer);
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

    fn of(fx: &[Effect], t: MessageType) -> Vec<&Packet> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Send { packet, .. } if packet.ptype == t as u8 => Some(packet),
                _ => None,
            })
            .collect()
    }

    fn only(p: &Packet) -> Vec<Effect> {
        vec![Effect::Send {
            packet: p.clone(),
            target: Target::All,
            delay: Duration::ZERO,
        }]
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

    fn established_pair() -> (Mesh, Mesh) {
        let (mut a, mut b) = linked_pair();
        let fx = a
            .send_private(b.peer_id(), "setup", NOW, &mut rng())
            .unwrap();
        pump(&mut a, &mut b, fx, NOW);
        assert!(a.has_session(b.peer_id()) && b.has_session(a.peer_id()));
        assert!(a.dms.pending.is_empty(), "setup message acknowledged");
        (a, b)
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
        assert!(a.dms.pending.is_empty());

        // Second message goes straight out on the session.
        let fx = b
            .send_private(a.peer_id(), "hola a", NOW, &mut rng())
            .unwrap();
        assert_eq!(statuses(&fx), vec![DmStatus::Sending, DmStatus::Sent]);
        let at_a = deliver(&fx, &mut a, 1, NOW);
        assert_eq!(private_msgs(&at_a)[0].text, "hola a");
        // Both sides keep a log for snapshots.
        assert_eq!(a.private_log().0.len(), 2);
        assert_eq!(b.private_log().0.len(), 2);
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
        let mut texts = Vec::new();
        for _ in 0..6 {
            let next_b = deliver(&at_a, &mut b, 2, NOW);
            let next_a = deliver(&at_b, &mut a, 1, NOW);
            at_a = next_a;
            at_b = next_b;
            for m in private_msgs(&at_a).into_iter().chain(private_msgs(&at_b)) {
                assert!(!m.mine);
                texts.push(m.text.clone());
            }
        }
        assert!(a.has_session(b.peer_id()) && b.has_session(a.peer_id()));
        texts.sort();
        assert_eq!(texts, vec!["from a", "from b"]);
    }

    #[test]
    fn duplicate_ciphertext_shown_once_and_not_relayed() {
        let (mut a, mut b) = established_pair();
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
        for _ in 0..8 {
            now += HANDSHAKE_TIMEOUT_MS + 1;
            let fx = a.tick(now, &mut rng());
            failed |= statuses(&fx).contains(&DmStatus::Failed);
        }
        assert!(failed);
        assert!(a.dms.pending.is_empty());
    }

    #[test]
    fn garbage_does_not_break_a_session() {
        let (mut a, mut b) = established_pair();
        let mut junk = Packet::new(MessageType::NoiseHandshake, a.peer_id(), vec![7; 64]);
        junk.recipient = Some(b.peer_id());
        junk.timestamp = NOW;
        deliver(&only(&junk), &mut b, 2, NOW);
        assert!(b.has_session(a.peer_id()));
        let fx = a
            .send_private(b.peer_id(), "sigue", NOW, &mut rng())
            .unwrap();
        assert_eq!(private_msgs(&deliver(&fx, &mut b, 2, NOW))[0].text, "sigue");
    }

    #[test]
    fn forged_ciphertext_keeps_the_session_and_sends_nothing() {
        let (a, mut b) = established_pair();
        for i in 0..20u8 {
            let mut forged = Packet::new(MessageType::NoiseEncrypted, a.peer_id(), vec![i; 40]);
            forged.recipient = Some(b.peer_id());
            forged.timestamp = NOW + i as u64;
            let fx = deliver(&only(&forged), &mut b, 2, NOW + i as u64 * 6_000);
            assert!(of(&fx, MessageType::NoiseHandshake).is_empty());
        }
        assert!(b.has_session(a.peer_id()));
    }

    #[test]
    fn spoofed_ciphertext_from_strangers_is_ignored() {
        let (_, mut b) = linked_pair();
        for i in 0..100u64 {
            let stranger = Identity::generate();
            let mut p = Packet::new(MessageType::NoiseEncrypted, stranger.peer_id(), vec![1; 40]);
            p.recipient = Some(b.peer_id());
            p.timestamp = NOW + i;
            let fx = deliver(&only(&p), &mut b, 2, NOW);
            assert!(of(&fx, MessageType::NoiseHandshake).is_empty());
        }
        assert_eq!(b.handshakes_in_flight(), 0);
    }

    fn stranger_message_one(to: PeerId, now: u64) -> Packet {
        let liar = Identity::generate();
        let (_, m1) = Handshake::initiate(&liar.noise_secret_bytes()).unwrap();
        let mut p = Packet::new(MessageType::NoiseHandshake, liar.peer_id(), m1);
        p.recipient = Some(to);
        p.timestamp = now;
        p
    }

    #[test]
    fn spoofed_initiations_are_bounded() {
        let (_, mut b) = linked_pair();
        let mut replies = 0;
        for _ in 0..(HANDSHAKES_MAX + 40) {
            let p = stranger_message_one(b.peer_id(), NOW);
            let fx = b.on_frame(2, &wire(&p), NOW, &mut rng());
            replies += of(&fx, MessageType::NoiseHandshake).len();
        }
        assert!(b.handshakes_in_flight() <= HANDSHAKES_MAX);
        assert_eq!(replies, RESPONSES_PER_MINUTE.min(HANDSHAKES_MAX));
        // They expire, freeing room for real peers.
        b.tick(NOW + HANDSHAKE_TIMEOUT_MS + 1, &mut rng());
        assert_eq!(b.handshakes_in_flight(), 0);
    }

    #[test]
    fn stranger_flood_cannot_fail_or_block_our_messages() {
        let (mut a, mut b) = established_pair();
        a.dms = Dms::default(); // force a fresh handshake for the next DM
        b.dms = Dms::default();
        for _ in 0..(HANDSHAKES_MAX + 40) {
            let p = stranger_message_one(a.peer_id(), NOW);
            a.on_frame(1, &wire(&p), NOW, &mut rng());
        }
        // Our own handshake still goes out, and the DM gets through.
        let fx = a
            .send_private(b.peer_id(), "pese a todo", NOW, &mut rng())
            .unwrap();
        assert_eq!(of(&fx, MessageType::NoiseHandshake).len(), 1);
        let (at_a, at_b) = pump(&mut a, &mut b, fx, NOW);
        assert_eq!(private_msgs(&at_b)[0].text, "pese a todo");
        assert!(!statuses(&at_a).contains(&DmStatus::Failed));
    }

    #[test]
    fn handshake_budget_counts_messages_like_ios() {
        let (mut a, b) = linked_pair();
        let peer = b.peer_id();
        // An initiation sends message 1 and 3: 2 of iOS's 10 per minute.
        for _ in 0..5 {
            assert!(a.handshake_allowed(peer, NOW, false));
        }
        assert!(!a.handshake_allowed(peer, NOW, false));
        assert!(!a.handshake_allowed(peer, NOW, true));
        // The window slides after a minute; a response costs 1.
        let later = NOW + 60_000;
        for _ in 0..10 {
            assert!(a.handshake_allowed(peer, later, true));
        }
        assert!(!a.handshake_allowed(peer, later, true));
    }

    #[test]
    fn message_one_flood_from_one_peer_is_rate_limited() {
        let (a, mut b) = linked_pair();
        let mut replies = 0;
        for i in 0..200u64 {
            let liar = Identity::generate();
            let (_, m1) = Handshake::initiate(&liar.noise_secret_bytes()).unwrap();
            let mut p = Packet::new(MessageType::NoiseHandshake, a.peer_id(), m1);
            p.recipient = Some(b.peer_id());
            p.timestamp = NOW + i;
            let fx = b.on_frame(2, &wire(&p), NOW + i * 10, &mut rng());
            replies += of(&fx, MessageType::NoiseHandshake).len();
        }
        assert!(replies <= HANDSHAKES_PER_PEER_MINUTE, "{replies} replies");
    }

    #[test]
    fn forged_crossing_cannot_burn_our_attempts() {
        // Only the higher peer ID yields on a crossed message 1.
        let (mut a, mut b) = linked_pair();
        if a.peer_id() < b.peer_id() {
            std::mem::swap(&mut a, &mut b);
        }
        let (ia, ib) = (a.peer_id(), b.peer_id());
        let fx = a.send_private(ib, "insisto", NOW, &mut rng()).unwrap();
        assert_eq!(of(&fx, MessageType::NoiseHandshake).len(), 1);
        // A forger replays "b's" message 1 at a for two minutes.
        let mut now = NOW;
        let mut failed = false;
        for i in 0..240u64 {
            now += 500;
            let liar = Identity::generate();
            let (_, m1) = Handshake::initiate(&liar.noise_secret_bytes()).unwrap();
            let mut p = Packet::new(MessageType::NoiseHandshake, ib, m1);
            p.recipient = Some(ia);
            p.timestamp = now + i;
            a.on_frame(1, &wire(&p), now, &mut rng());
            failed |= statuses(&a.tick(now, &mut rng())).contains(&DmStatus::Failed);
        }
        assert!(!failed, "forged crossings must not exhaust the attempts");
        // The forger stops; the next retry reaches the real b.
        let mut delivered = false;
        for _ in 0..40 {
            now += 3_000;
            let fx = a.tick(now, &mut rng());
            let (at_a, at_b) = pump(&mut a, &mut b, fx, now);
            delivered |= private_msgs(&at_b).iter().any(|m| m.text == "insisto");
            failed |= statuses(&at_a).contains(&DmStatus::Failed);
            if delivered {
                break;
            }
        }
        assert!(delivered && !failed);
    }

    #[test]
    fn slow_ack_is_not_a_failure() {
        let (mut a, mut b) = established_pair();
        let fx = a
            .send_private(b.peer_id(), "lento", NOW, &mut rng())
            .unwrap();
        let ack = deliver(&fx, &mut b, 2, NOW);
        // The ack takes 20 s over a long relay path; a re-handshakes meanwhile.
        let fx = a.tick(NOW + 20_000, &mut rng());
        assert!(!statuses(&fx).contains(&DmStatus::Failed));
        let at_a = deliver(&ack, &mut a, 1, NOW + 20_000);
        assert!(statuses(&at_a).contains(&DmStatus::Delivered));
        assert!(a.dms.pending.is_empty());
    }

    #[test]
    fn repeated_spoofed_message_one_cannot_mute_us() {
        let (mut a, mut b) = established_pair();
        let mut now = NOW;
        for i in 0..12u64 {
            now += 3_000;
            let liar = Identity::generate(); // wrong key: can never finish
            let (_, m1) = Handshake::initiate(&liar.noise_secret_bytes()).unwrap();
            let mut p = Packet::new(MessageType::NoiseHandshake, a.peer_id(), m1);
            p.recipient = Some(b.peer_id());
            p.timestamp = now + i;
            b.on_frame(2, &wire(&p), now, &mut rng());
            b.tick(now, &mut rng());
            // b can still talk to a the whole time.
            let fx = b
                .send_private(a.peer_id(), "aqui", now, &mut rng())
                .unwrap();
            assert_eq!(of(&fx, MessageType::NoiseEncrypted).len(), 1, "round {i}");
            // a reads it with the untouched session and acknowledges it.
            let at_a = deliver(&fx, &mut a, 1, now);
            assert_eq!(private_msgs(&at_a).len(), 1, "round {i}");
            deliver(&at_a, &mut b, 2, now);
            assert!(b.dms.pending.is_empty(), "round {i}");
        }
        b.tick(now + HANDSHAKE_TIMEOUT_MS + 1, &mut rng());
        assert!(b.has_session(a.peer_id()));
    }

    #[test]
    fn peer_that_lost_its_session_gets_a_rehandshake_and_resend() {
        let (mut a, mut b) = established_pair();
        // b restarts: same identity, no sessions (Android doesn't recover).
        b.dms = Dms::default();
        let fx = a
            .send_private(b.peer_id(), "llegas?", NOW, &mut rng())
            .unwrap();
        assert_eq!(statuses(&fx), vec![DmStatus::Sending, DmStatus::Sent]);
        // b can't read it; pretend it drops it silently like Android does.
        // a notices the missing ack and re-handshakes.
        let fx = a.tick(NOW + ACK_TIMEOUT_MS + 1, &mut rng());
        assert_eq!(of(&fx, MessageType::NoiseHandshake).len(), 1);
        let (at_a, at_b) = pump(&mut a, &mut b, fx, NOW + ACK_TIMEOUT_MS + 1);
        let got = private_msgs(&at_b);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "llegas?");
        assert!(statuses(&at_a).contains(&DmStatus::Delivered));
        assert!(a.dms.pending.is_empty());
    }

    #[test]
    fn unacknowledged_messages_eventually_fail() {
        let (mut a, b) = established_pair();
        a.send_private(b.peer_id(), "eco", NOW, &mut rng()).unwrap();
        let mut now = NOW;
        let mut failed_at = None;
        let mut handshakes: Vec<u64> = Vec::new();
        for _ in 0..100 {
            now += 3_000;
            let fx = a.tick(now, &mut rng());
            handshakes.extend(of(&fx, MessageType::NoiseHandshake).iter().map(|_| now));
            if failed_at.is_none() && statuses(&fx).contains(&DmStatus::Failed) {
                failed_at = Some(now);
            }
        }
        // Retries outlast iOS's 60 s rollback cooldown, then give up.
        let failed_at = failed_at.expect("eventually fails");
        assert!(
            failed_at - NOW > 60_000,
            "gave up after {} ms",
            failed_at - NOW
        );
        assert!(a.dms.pending.is_empty());
        // Never more than iOS's 10 handshake messages per peer per minute:
        // each initiation sent here is message 1, and message 3 follows it.
        for (i, t) in handshakes.iter().enumerate() {
            let in_minute = handshakes[i..].iter().filter(|u| **u - *t < 60_000).count();
            assert!(2 * in_minute <= HANDSHAKES_PER_PEER_MINUTE);
        }
    }

    #[test]
    fn ciphertext_that_overtakes_message_three_is_kept() {
        let (mut a, mut b) = linked_pair();
        let fx = a
            .send_private(b.peer_id(), "rapido", NOW, &mut rng())
            .unwrap();
        let m2 = deliver(&fx, &mut b, 2, NOW);
        let fx = deliver(&m2, &mut a, 1, NOW);
        let m3 = of(&fx, MessageType::NoiseHandshake)[0].clone();
        let ct = of(&fx, MessageType::NoiseEncrypted)[0].clone();
        // The ciphertext arrives first.
        assert!(private_msgs(&deliver(&only(&ct), &mut b, 2, NOW)).is_empty());
        let after = deliver(&only(&m3), &mut b, 2, NOW);
        assert_eq!(private_msgs(&after)[0].text, "rapido");
    }

    #[test]
    fn favorite_notices_are_acked_not_shown() {
        let (mut a, mut b) = established_pair();
        let fx = a
            .send_private(b.peer_id(), "[FAVORITED]:npub1xyz", NOW, &mut rng())
            .unwrap();
        let at_b = deliver(&fx, &mut b, 2, NOW);
        assert!(private_msgs(&at_b).is_empty());
        let at_a = deliver(&at_b, &mut a, 1, NOW);
        assert!(statuses(&at_a).contains(&DmStatus::Delivered));
    }

    #[test]
    fn receipts_only_count_from_the_recipient() {
        let (mut a, mut b) = established_pair();
        let fx = a
            .send_private(b.peer_id(), "para b", NOW, &mut rng())
            .unwrap();
        let id = private_msgs(&fx)[0].id.clone();
        // A third peer with its own session forges a receipt for it.
        let (mut c, _) = linked_pair();
        let mut out = Vec::new();
        a.on_receipt(c.peer_id(), &id, DmStatus::Read, &mut out);
        assert!(statuses(&out).is_empty());
        assert!(!a.dms.pending.is_empty());
        let _ = &mut c;
        // The real one counts.
        let at_b = deliver(&fx, &mut b, 2, NOW);
        let at_a = deliver(&at_b, &mut a, 1, NOW);
        assert!(statuses(&at_a).contains(&DmStatus::Delivered));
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
