use std::collections::{HashMap, VecDeque};

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use tui_input::{Input, InputRequest, backend::crossterm::EventHandler};

use crate::types::{
    Action, FailedSend, HISTORY_LIMIT, MAX_TEXT_BYTES, Message, Notice, Room, Update,
    parse_geohash, send_failure_notice,
};

const MAX_SAVED_DRAFTS: usize = 16;
const SCROLL_LINES: usize = 10;

pub struct App {
    pub nickname: String,
    pub room: Room,
    pub geohash: Option<String>,
    pub mesh_status: String,
    pub internet_status: String,
    pub internet_connected: usize,
    pub peers: Vec<bitchatd::PeerView>,
    pub input: Input,
    pub notice: Option<Notice>,
    pub help: bool,
    /// Number of lines above the bottom of the current conversation.
    pub scroll: usize,
    mesh_messages: VecDeque<Message>,
    internet_messages: VecDeque<Message>,
    private_messages: HashMap<String, VecDeque<Message>>,
    /// Delivery state of our own direct messages, by message ID.
    pub dm_status: HashMap<String, bitchatd::DmStatus>,
    /// Direct rooms with messages not yet looked at.
    pub unread: std::collections::HashSet<String>,
    /// Private message IDs cleared with /clear (the daemon still has them).
    dismissed: std::collections::HashSet<String>,
    failed_sends: VecDeque<FailedSend>,
    drafts: HashMap<Room, Input>,
    last_mesh_state: Option<bitchatd::RadioState>,
}

/// Case-insensitive form used to compare names. Greek final sigma folds to
/// σ so that a name lowercased as a whole (`ΑΣ` → `ας`) and one folded char
/// by char (`Σ` → `σ`) compare equal.
fn fold(s: &str) -> String {
    s.to_lowercase().replace('ς', "σ")
}

/// `text` without a leading `folded_name` (see [`fold`]), compared
/// case-insensitively. Works on whole characters of the original, so
/// lowercasing that changes byte lengths (`İ` → `i̇`) can't split a character.
fn strip_prefix_caseless<'a>(text: &'a str, folded_name: &str) -> Option<&'a str> {
    if folded_name.is_empty() {
        return Some(text);
    }
    let mut folded = String::new();
    for (index, ch) in text.char_indices() {
        folded.extend(ch.to_lowercase().map(|c| if c == 'ς' { 'σ' } else { c }));
        if folded == folded_name {
            return Some(&text[index + ch.len_utf8()..]);
        }
        if !folded_name.starts_with(&folded) {
            return None;
        }
    }
    None
}

impl App {
    pub fn new(nickname: String, geohash: Option<String>) -> Self {
        let internet_status = if geohash.is_some() {
            "Connecting"
        } else {
            "not joined"
        };
        let room = geohash
            .as_ref()
            .map_or(Room::Mesh, |hash| Room::Internet(hash.clone()));
        Self {
            nickname,
            room,
            geohash,
            mesh_status: "Starting".into(),
            internet_status: internet_status.into(),
            internet_connected: 0,
            peers: Vec::new(),
            input: Input::default(),
            notice: None,
            help: false,
            scroll: 0,
            mesh_messages: VecDeque::new(),
            internet_messages: VecDeque::new(),
            private_messages: HashMap::new(),
            dm_status: HashMap::new(),
            unread: Default::default(),
            dismissed: Default::default(),
            failed_sends: VecDeque::new(),
            drafts: HashMap::new(),
            last_mesh_state: None,
        }
    }

    pub fn apply_mesh(&mut self, snapshot: bitchatd::Snapshot) {
        self.nickname = snapshot.me.nickname;
        self.peers = snapshot.peers;
        self.mesh_status = match snapshot.radio.state {
            bitchatd::RadioState::AdapterOff => {
                if self.last_mesh_state != Some(bitchatd::RadioState::AdapterOff)
                    && self.notice.is_none()
                {
                    self.notice = Some(
                        "Bluetooth adapter off: rfkill unblock bluetooth; bluetoothctl power on"
                            .into(),
                    );
                }
                "adapter off".into()
            }
            bitchatd::RadioState::NoAdapter => "no adapter".into(),
            bitchatd::RadioState::Off => "off".into(),
            bitchatd::RadioState::Starting => "starting".into(),
            bitchatd::RadioState::Error => snapshot
                .radio
                .detail
                .unwrap_or_else(|| "Radio error".into()),
            bitchatd::RadioState::Running => match snapshot.radio.links {
                0 => "searching".into(),
                1 => "1 link".into(),
                links => format!("{links} links"),
            },
        };
        self.last_mesh_state = Some(snapshot.radio.state);
        // Private messages and statuses arrive through the snapshot too, so
        // nothing is lost when change events lag.
        // Cleared IDs the daemon has since forgotten need no memory either.
        let live: std::collections::HashSet<&str> =
            snapshot.private.iter().map(|m| m.id.as_str()).collect();
        self.dismissed.retain(|id| live.contains(id.as_str()));
        for m in snapshot.private {
            let room = Room::Private(m.peer_id.clone());
            let known = self.dismissed.contains(&m.id)
                || self
                    .private_messages
                    .get(&m.peer_id)
                    .is_some_and(|q| q.iter().any(|old| old.id == m.id));
            if !known {
                self.apply(Update::Message(Message {
                    id: m.id,
                    room,
                    author: m.peer_id,
                    nickname: m.nickname,
                    text: m.text,
                    timestamp_ms: m.timestamp,
                    mine: m.mine,
                }));
            }
        }
        for (id, status) in snapshot.dm_status {
            self.apply(Update::DmStatus { id, status });
        }
        self.mesh_messages.clear();
        for message in snapshot.messages {
            self.insert(Message {
                id: message.id,
                room: Room::Mesh,
                author: message.sender_id,
                nickname: message.nickname,
                text: message.text,
                timestamp_ms: message.timestamp,
                mine: message.mine,
            });
        }
    }

    pub fn apply(&mut self, update: Update) {
        match update {
            Update::Message(message) => {
                if matches!(&message.room, Room::Internet(hash) if self.geohash.as_ref() != Some(hash))
                {
                    return;
                }
                if let Room::Private(id) = &message.room
                    && !message.mine
                    && self.room != message.room
                {
                    let from = bitchatd::clean_message(&message.nickname);
                    self.notice = Some(
                        format!("Private message from {from} — type @{from} or press Tab").into(),
                    );
                    self.unread.insert(id.clone());
                }
                self.insert(message);
            }
            Update::DmStatus { id, status } => {
                // Never move backwards (a late "sent" after "delivered").
                use bitchatd::DmStatus::*;
                let rank = |s: &bitchatd::DmStatus| match s {
                    Sending => 0,
                    Failed => 1,
                    Sent => 2,
                    Delivered => 3,
                    Read => 4,
                };
                let entry = self.dm_status.entry(id).or_insert(status);
                if rank(&status) >= rank(entry) {
                    *entry = status;
                }
            }
            Update::InternetStatus {
                geohash,
                detail,
                connected,
            } => {
                if geohash != self.geohash {
                    return;
                }
                self.internet_status = detail;
                self.internet_connected = connected;
            }
            Update::Notice(notice) => self.notice = Some(notice),
            Update::SendFailed { room, text, reason } => {
                let mut restored = bitchatd::clean_message(&text).replace(['\n', '\t'], " ");
                while restored.len() > MAX_TEXT_BYTES {
                    restored.pop();
                }
                if !restored.is_empty() {
                    if self.room == room {
                        if self.input.value().is_empty() {
                            self.input = Input::new(restored);
                        }
                    } else if !self.drafts.contains_key(&room)
                        && self.drafts.len() < MAX_SAVED_DRAFTS
                    {
                        self.drafts.insert(room.clone(), Input::new(restored));
                    }
                }
                self.notice = Some(Notice::in_room(
                    room.clone(),
                    send_failure_notice(&room, &text, &reason),
                ));
                self.failed_sends.push_back(FailedSend {
                    room,
                    text,
                    reason,
                    timestamp_ms: chrono::Utc::now()
                        .timestamp_millis()
                        .try_into()
                        .unwrap_or_default(),
                });
                if self.failed_sends.len() > HISTORY_LIMIT {
                    self.failed_sends.pop_front();
                }
            }
        }
    }

    fn insert(&mut self, message: Message) {
        let messages = match &message.room {
            Room::Mesh => &mut self.mesh_messages,
            Room::Internet(_) => &mut self.internet_messages,
            Room::Private(id) => self.private_messages.entry(id.clone()).or_default(),
        };
        if messages.iter().any(|old| old.id == message.id) {
            return;
        }
        let index = messages.partition_point(|old| old.timestamp_ms <= message.timestamp_ms);
        messages.insert(index, message);
        if messages.len() > HISTORY_LIMIT {
            messages.pop_front();
        }
    }

    fn switch_room(&mut self, room: Room) -> bool {
        if self.room == room {
            return true;
        }
        if !self.input.value().is_empty()
            && self.drafts.len() >= MAX_SAVED_DRAFTS
            && !self.drafts.contains_key(&room)
        {
            self.notice =
                Some("Draft limit reached. Send or clear this draft before switching rooms".into());
            return false;
        }
        let destination = self.drafts.remove(&room).unwrap_or_default();
        let previous = std::mem::replace(&mut self.input, destination);
        if !previous.value().is_empty() {
            self.drafts.insert(self.room.clone(), previous);
        }
        if let Room::Private(id) = &room {
            self.unread.remove(id);
        }
        self.room = room;
        self.scroll = 0;
        true
    }

    pub fn join_channel(&mut self, geohash: String) -> bool {
        if !self.switch_room(Room::Internet(geohash.clone())) {
            return false;
        }
        if self.geohash.as_deref() != Some(&geohash) {
            self.internet_messages.clear();
        }
        self.geohash = Some(geohash);
        self.internet_status = "connecting".into();
        self.internet_connected = 0;
        true
    }

    pub fn messages(&self) -> &VecDeque<Message> {
        static EMPTY: VecDeque<Message> = VecDeque::new();
        match &self.room {
            Room::Mesh => &self.mesh_messages,
            Room::Internet(_) => &self.internet_messages,
            Room::Private(id) => self.private_messages.get(id).unwrap_or(&EMPTY),
        }
    }

    /// Open direct-message rooms, most recent first.
    pub fn private_rooms(&self) -> Vec<String> {
        let mut rooms: Vec<(u64, &String)> = self
            .private_messages
            .iter()
            .map(|(id, m)| (m.back().map_or(0, |m| m.timestamp_ms), id))
            .collect();
        rooms.sort_by_key(|r| std::cmp::Reverse(r.0));
        rooms.into_iter().map(|(_, id)| id.clone()).collect()
    }

    /// Display label: direct rooms show the peer's nickname when known.
    /// Nickname for a private room's peer, if we know one.
    fn room_nick(&self, id: &str) -> Option<String> {
        self.peers
            .iter()
            .find(|p| p.id == id)
            .map(|p| p.nickname.clone())
            .or_else(|| {
                self.private_messages
                    .get(id)
                    .and_then(|m| m.iter().rev().find(|m| !m.mine))
                    .map(|m| m.nickname.clone())
            })
    }

    /// Everyone we can address: nearby peers and open private rooms.
    fn contacts(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .peers
            .iter()
            .map(|p| (p.id.clone(), p.nickname.clone()))
            .collect();
        for id in self.private_messages.keys() {
            if !out.iter().any(|(known, _)| known == id)
                && let Some(nick) = self.room_nick(id)
            {
                out.push((id.clone(), nick));
            }
        }
        out
    }

    fn nick_is_shared(&self, id: &str, nick: &str) -> bool {
        self.contacts()
            .iter()
            .any(|(other, n)| other != id && fold(n) == fold(nick))
    }

    /// Display label: `@nick`, plus the ID's tail when two contacts share
    /// a nickname (`@nick·a1b2c3`), so lookalikes can't hide.
    pub fn room_label(&self, room: &Room) -> String {
        match room {
            Room::Private(id) => match self.room_nick(id) {
                Some(nick) if self.nick_is_shared(id, &nick) => {
                    format!("@{nick}·{}", &id[id.len().saturating_sub(6)..])
                }
                Some(nick) => format!("@{nick}"),
                None => room.label(),
            },
            _ => room.label(),
        }
    }

    /// Resolve a whole name: a nickname (case-insensitive, spaces allowed),
    /// `nick·<id tail>` as shown in labels, or 4+ hex characters from the
    /// start or end of a peer ID (the sidebar shows the end). A hex string
    /// that is also someone else's nickname is ambiguous: a peer can't take
    /// over another's ID by naming itself after it.
    fn resolve(&self, name: &str) -> Result<String, String> {
        let name = name.trim().trim_start_matches('@').trim();
        let lower = fold(name);
        let contacts = self.contacts();
        let by_nick = |nick: &str, tail: Option<&str>| -> Vec<String> {
            contacts
                .iter()
                .filter(|(id, n)| fold(n) == nick && tail.is_none_or(|t| id.ends_with(t)))
                .map(|(id, _)| id.clone())
                .collect()
        };
        // The whole text as a nickname first (nicknames may contain '·').
        let mut hits = by_nick(&lower, None);
        if hits.is_empty()
            && let Some((nick, tail)) = lower.rsplit_once('·')
        {
            hits = by_nick(nick, Some(tail));
        }
        let hex = lower.len() >= 4 && lower.chars().all(|c| c.is_ascii_hexdigit());
        let by_id: Vec<String> = contacts
            .iter()
            .filter(|(id, _)| hex && (id.starts_with(&lower) || id.ends_with(&lower)))
            .map(|(id, _)| id.clone())
            .collect();
        let mut all = hits.clone();
        for id in &by_id {
            if !all.contains(id) {
                all.push(id.clone());
            }
        }
        match (hits.len(), all.as_slice()) {
            (_, [one]) => Ok(one.clone()),
            (_, []) => Err(format!("No nearby peer named {name}")),
            (n, _) if n > 1 => Err(format!(
                "Several peers are called {name}; add the ID shown in the sidebar: @{name}·<id>"
            )),
            (0, _) => Err(format!(
                "Several peer IDs match {name}; type more of the ID"
            )),
            _ => Err(format!(
                "{name} matches a nickname and another peer's ID; type more of the ID"
            )),
        }
    }

    /// The longest known name at the start of `text`, and what follows it.
    /// Nicknames may contain spaces, so if a shorter name of another peer
    /// also fits (`bob` vs `bob hello`), the choice is refused as ambiguous.
    fn resolve_leading<'a>(&self, text: &'a str) -> Result<(String, &'a str), String> {
        let text = text.trim_start().trim_start_matches('@');
        // (folded name, written as `nick·<id tail>`, which is never ambiguous)
        let mut names: Vec<(String, bool)> = Vec::new();
        for (id, nick) in self.contacts() {
            names.push((fold(&nick), false));
            let tail = &id[id.len().saturating_sub(6)..];
            names.push((format!("{}·{tail}", fold(&nick)), true));
        }
        names.sort_by_key(|(n, _)| std::cmp::Reverse(n.chars().count()));
        let mut best: Option<(String, &'a str, &'a str)> = None;
        for (name, explicit) in names {
            let Some(rest) = strip_prefix_caseless(text, &name) else {
                continue;
            };
            if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
                continue;
            }
            let head = &text[..text.len() - rest.len()];
            match &best {
                None if explicit => return Ok((self.resolve(head)?, rest)),
                None => best = Some((self.resolve(head)?, head, rest)),
                Some((id, long, _)) => {
                    if self.resolve(head).is_ok_and(|other| &other != id) {
                        return Err(format!(
                            "\"{long}\" and \"{head}\" are different peers; \
                             write @nick·<id> as shown in the sidebar"
                        ));
                    }
                }
            }
        }
        if let Some((id, _, rest)) = best {
            return Ok((id, rest));
        }
        let (first, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        Ok((self.resolve(first)?, rest))
    }

    /// Whether `text` is a known nickname followed by more words (a public
    /// mention). Which peer it names doesn't matter: nothing is routed by it.
    fn starts_with_known_name(&self, text: &str) -> bool {
        self.contacts().iter().any(|(_, nick)| {
            strip_prefix_caseless(text, &fold(nick)).is_some_and(|rest| {
                rest.starts_with(char::is_whitespace) && !rest.trim().is_empty()
            })
        })
    }

    pub fn open_private(&mut self, peer_id: String) -> bool {
        self.private_messages.entry(peer_id.clone()).or_default();
        self.switch_room(Room::Private(peer_id))
    }

    pub fn failed_sends(&self) -> impl Iterator<Item = &FailedSend> {
        self.failed_sends
            .iter()
            .filter(|send| send.room == self.room)
    }

    pub fn notice_text(&self) -> Option<&str> {
        self.notice.as_ref().and_then(|notice| {
            (notice.room.as_ref().is_none_or(|room| room == &self.room))
                .then_some(notice.text.as_str())
        })
    }

    pub fn handle_event(&mut self, event: Event) -> Option<Action> {
        if let Event::Paste(text) = &event {
            if !self.help {
                for c in bitchatd::clean_message(text).chars() {
                    let c = if c == '\n' || c == '\t' { ' ' } else { c };
                    if self.input.value().len() + c.len_utf8() > MAX_TEXT_BYTES {
                        break;
                    }
                    self.input.handle(InputRequest::InsertChar(c));
                }
            }
            return None;
        }
        let Event::Key(key) = event else { return None };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Action::Quit);
        }
        match key.code {
            KeyCode::F(1) => self.help = !self.help,
            KeyCode::Esc if self.help => self.help = false,
            KeyCode::Esc => self.input.reset(),
            KeyCode::Tab if !self.help => {
                // Cycle #mesh → #geohash → each open @dm → #mesh.
                let mut cycle = vec![Room::Mesh];
                cycle.extend(self.geohash.iter().map(|h| Room::Internet(h.clone())));
                let mut dms: Vec<String> = self.private_messages.keys().cloned().collect();
                dms.sort();
                cycle.extend(dms.into_iter().map(Room::Private));
                let at = cycle.iter().position(|r| r == &self.room).unwrap_or(0);
                let room = cycle[(at + 1) % cycle.len()].clone();
                self.switch_room(room);
            }
            KeyCode::PageUp if !self.help => self.scroll = self.scroll.saturating_add(SCROLL_LINES),
            KeyCode::PageDown if !self.help => {
                self.scroll = self.scroll.saturating_sub(SCROLL_LINES)
            }
            KeyCode::Enter if !self.help => return self.submit(),
            _ if !self.help => {
                if let KeyCode::Char(character) = key.code
                    && bitchatd::clean_message(&character.to_string()).is_empty()
                {
                    return None;
                }
                let mut input = self.input.clone();
                input.handle_event(&Event::Key(key));
                if input.value().len() <= MAX_TEXT_BYTES {
                    self.input = input;
                }
            }
            _ => {}
        }
        None
    }

    fn submit(&mut self) -> Option<Action> {
        let text = self.input.value().trim().to_owned();
        if text.is_empty() {
            self.input.reset();
            return None;
        }
        if let Some(body) = text.strip_prefix("//") {
            self.input.reset();
            return Some(Action::Send {
                room: self.room.clone(),
                text: format!("/{body}"),
                nickname: self.nickname.clone(),
            });
        }
        if let Some(alias) = text.strip_prefix('#') {
            let alias = alias.trim().to_ascii_lowercase();
            if alias == "mesh" {
                self.input.reset();
                self.switch_room(Room::Mesh);
                return None;
            }
            if self.geohash.as_deref() == Some(alias.as_str()) {
                self.input.reset();
                self.switch_room(Room::Internet(alias));
                return None;
            }
        }
        // `@name` opens that private room and is never sent, so reaching for
        // a DM can't leak into a public room. `@name text` for someone we
        // know is an ordinary public mention.
        if let Some(rest) = text.strip_prefix('@')
            && !rest.trim().is_empty()
        {
            match self.resolve(rest) {
                Ok(id) => {
                    self.input.reset();
                    self.open_private(id);
                    return None;
                }
                Err(error) => {
                    let mention = self.starts_with_known_name(rest);
                    if !mention {
                        self.input.reset();
                        self.notice = Some(error.into());
                        return None;
                    }
                }
            }
        }
        if !text.starts_with('/') {
            self.input.reset();
            return Some(Action::Send {
                room: self.room.clone(),
                text,
                nickname: self.nickname.clone(),
            });
        }
        if let Some(rest) = text
            .strip_prefix("/msg ")
            .or_else(|| text.strip_prefix("/dm "))
        {
            self.input.reset();
            let (peer, body) = match self.resolve_leading(rest) {
                Ok(found) => found,
                Err(error) => {
                    self.notice = Some(error.into());
                    return None;
                }
            };
            if !self.open_private(peer.clone()) {
                return None;
            }
            let body = body.trim();
            if body.is_empty() {
                return None;
            }
            return Some(Action::Send {
                room: Room::Private(peer),
                text: body.to_owned(),
                nickname: self.nickname.clone(),
            });
        }
        if let Some(name) = text.strip_prefix("/nick ") {
            let action = match bitchatd::sanitize_nickname(name) {
                Some(name) => Some(Action::Nickname(name)),
                None => {
                    self.notice = Some("Invalid nickname".into());
                    None
                }
            };
            self.input.reset();
            return action;
        }
        let mut parts = text.split_whitespace();
        let command = parts.next().unwrap_or_default();
        let argument = parts.next();
        let no_extra = parts.next().is_none();
        self.input.reset();
        match (command, argument, no_extra) {
            ("/join", Some(hash), true) => match parse_geohash(hash) {
                Ok(hash) => Some(Action::Join(hash)),
                Err(error) => {
                    self.notice = Some(error.to_string().into());
                    None
                }
            },
            ("/mesh", None, true) => {
                self.switch_room(Room::Mesh);
                None
            }
            ("/internet", None, true) => {
                if let Some(hash) = &self.geohash {
                    self.switch_room(Room::Internet(hash.clone()));
                } else {
                    self.notice = Some("Join a location first: /join <geohash>".into());
                }
                None
            }
            ("/radio", Some(mode), true) => match bitchatd::Mode::parse(mode) {
                Some(mode) => Some(Action::Radio(mode)),
                None => {
                    self.notice = Some("Use /radio auto|balanced|saver|off".into());
                    None
                }
            },
            ("/clear", None, true) => {
                match &self.room {
                    Room::Mesh => self.mesh_messages.clear(),
                    Room::Internet(_) => self.internet_messages.clear(),
                    Room::Private(id) => {
                        if let Some(m) = self.private_messages.get_mut(id) {
                            self.dismissed.extend(m.drain(..).map(|m| m.id));
                        }
                        self.unread.remove(id);
                    }
                }
                self.failed_sends.retain(|send| send.room != self.room);
                if self
                    .notice
                    .as_ref()
                    .is_some_and(|notice| notice.room.as_ref() == Some(&self.room))
                {
                    self.notice = None;
                }
                self.scroll = 0;
                Some(Action::Clear(self.room.clone()))
            }
            ("/help", None, true) => {
                self.help = true;
                None
            }
            ("/quit", None, true) => Some(Action::Quit),
            ("/dm" | "/msg", _, _) => {
                self.notice = Some("Use /msg <nickname> [text]".into());
                None
            }
            _ => {
                self.notice = Some("Unknown command. F1 for help".into());
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    fn submit(app: &mut App, text: &str) -> Option<Action> {
        app.input = Input::new(text.into());
        app.handle_event(key(KeyCode::Enter))
    }
    fn message(id: &str, room: Room, time: u64) -> Message {
        Message {
            id: id.into(),
            room,
            author: "id".into(),
            nickname: "name".into(),
            text: "text".into(),
            timestamp_ms: time,
            mine: false,
        }
    }

    fn snapshot_with(ids: &[&str]) -> bitchatd::Snapshot {
        bitchatd::Snapshot {
            me: bitchatd::Me {
                peer_id: "id".into(),
                nickname: "me".into(),
                fingerprint: "fp".into(),
            },
            peers: Vec::new(),
            messages: ids
                .iter()
                .enumerate()
                .map(|(index, id)| bitchatd::ChatMessage {
                    id: (*id).into(),
                    sender_id: "sender".into(),
                    nickname: "bob".into(),
                    text: format!("text {id}"),
                    timestamp: index as u64,
                    mine: false,
                })
                .collect(),
            private: Vec::new(),
            dm_status: Vec::new(),
            settings: bitchatd::Settings::default(),
            radio: bitchatd::RadioStatus {
                state: bitchatd::RadioState::Running,
                links: 0,
                ..Default::default()
            },
            version: "test",
        }
    }

    #[test]
    fn commands_and_dm_safety() {
        let mut app = App::new("me".into(), None);
        // No such peer: nothing is sent, least of all to a public room.
        assert_eq!(submit(&mut app, "/dm alice secret"), None);
        assert_eq!(app.notice_text(), Some("No nearby peer named alice"));
        assert_eq!(
            submit(&mut app, "//dm secret"),
            Some(Action::Send {
                room: Room::Mesh,
                text: "/dm secret".into(),
                nickname: "me".into()
            })
        );
        assert_eq!(
            submit(&mut app, "/join #DR5RS"),
            Some(Action::Join("dr5rs".into()))
        );
        assert_eq!(app.room, Room::Mesh);
        assert_eq!(app.geohash, None);
        app.join_channel("dr5rs".into());
        assert_eq!(
            submit(&mut app, "/radio saver"),
            Some(Action::Radio(bitchatd::Mode::Saver))
        );
        assert_eq!(
            submit(&mut app, "/nick alice"),
            Some(Action::Nickname("alice".into()))
        );
        assert_eq!(
            submit(&mut app, "/clear"),
            Some(Action::Clear(Room::Internet("dr5rs".into())))
        );
    }

    #[test]
    fn drafts_and_unicode_byte_limit() {
        let mut app = App::new("me".into(), None);
        for _ in 0..MAX_TEXT_BYTES {
            app.handle_event(key(KeyCode::Char('é')));
        }
        assert!(app.input.value().len() <= MAX_TEXT_BYTES);
        assert!(app.input.value().ends_with('é'));
        app.input = Input::new("new draft".into());
        app.apply(Update::SendFailed {
            room: Room::Mesh,
            text: "old".into(),
            reason: "failed".into(),
        });
        assert_eq!(app.input.value(), "new draft");
        app.input.reset();
        app.apply(Update::SendFailed {
            room: Room::Mesh,
            text: "old".into(),
            reason: "failed".into(),
        });
        assert_eq!(app.input.value(), "old");
        app.handle_event(key(KeyCode::Char('🦀')));
        assert_eq!(app.input.value(), "old🦀");
        app.handle_event(key(KeyCode::Backspace));
        assert_eq!(app.input.value(), "old");
    }

    #[test]
    fn stale_channels_order_dedupe_and_limit() {
        let mut app = App::new("me".into(), Some("dr5rs".into()));
        app.apply(Update::Message(message(
            "old",
            Room::Internet("u4pr".into()),
            0,
        )));
        assert!(app.messages().is_empty());
        for i in (0..HISTORY_LIMIT + 3).rev() {
            app.apply(Update::Message(message(
                &format!("{i}"),
                app.room.clone(),
                i as u64,
            )));
        }
        app.apply(Update::Message(message("4", app.room.clone(), 4)));
        assert_eq!(app.messages().len(), HISTORY_LIMIT);
        assert_eq!(app.messages().front().unwrap().id, "3");
        app.join_channel("u4pr".into());
        assert!(app.messages().is_empty());
    }

    #[test]
    fn snapshot_uses_persisted_identity_and_short_radio_status() {
        let mut app = App::new("anon".into(), None);
        assert_eq!(app.internet_status, "not joined");
        app.apply_mesh(snapshot_with(&[]));
        assert_eq!(app.nickname, "me");
        assert_eq!(app.mesh_status, "searching");
        let with_links = |links| bitchatd::Snapshot {
            radio: bitchatd::RadioStatus {
                state: bitchatd::RadioState::Running,
                links,
                ..Default::default()
            },
            ..snapshot_with(&[])
        };
        app.apply_mesh(with_links(1));
        assert_eq!(app.mesh_status, "1 link");
        app.apply_mesh(with_links(4));
        assert_eq!(app.mesh_status, "4 links");
    }

    #[test]
    fn paste_uses_unicode_cursor_editing_without_executing_commands() {
        let mut app = App::new("me".into(), None);
        app.input = Input::new("ab".into()).with_cursor(1);
        assert_eq!(
            app.handle_event(Event::Paste("é\n\t\u{1b}[31m\u{202e}中".into())),
            None
        );
        assert_eq!(app.input.value(), "aé  [31m中b");
        assert_eq!(app.input.cursor(), "aé  [31m中".chars().count());
        app.input.reset();
        app.handle_event(Event::Paste("🦀".repeat(MAX_TEXT_BYTES)));
        assert_eq!(app.input.value().len(), MAX_TEXT_BYTES);
        assert!(app.input.value().chars().all(|c| c == '🦀'));
        app.handle_event(Event::Paste("no more".into()));
        assert_eq!(app.input.value().len(), MAX_TEXT_BYTES);
    }

    #[test]
    fn failed_text_stays_visible_without_overwriting_a_new_draft_or_room() {
        let mut app = App::new("me".into(), Some("dr5rs".into()));
        app.input = Input::new("new draft".into());
        app.apply(Update::SendFailed {
            room: Room::Internet("dr5rs".into()),
            text: "older text".into(),
            reason: "offline".into(),
        });
        assert_eq!(app.input.value(), "new draft");
        let notice = app.notice_text().unwrap();
        assert!(
            notice.contains("#dr5rs")
                && notice.contains("older text")
                && notice.contains("offline")
        );
        app.handle_event(key(KeyCode::Esc));
        app.handle_event(key(KeyCode::Tab));
        assert!(app.notice_text().is_none());
        app.apply(Update::SendFailed {
            room: Room::Internet("dr5rs".into()),
            text: "lost text".into(),
            reason: "timeout".into(),
        });
        assert_eq!(app.input.value(), "");
        assert!(app.notice_text().is_none());
        assert_eq!(app.failed_sends().count(), 0);
        app.handle_event(key(KeyCode::Tab));
        assert_eq!(app.input.value(), "lost text");
        assert!(app.notice_text().unwrap().contains("lost text"));
    }

    #[test]
    fn tab_keeps_per_room_text_and_cursor_until_each_room_submits() {
        let mut app = App::new("me".into(), Some("dr5rs".into()));
        app.handle_event(Event::Paste("mesh".into())); // Starts in Internet, not mesh.
        assert_eq!(app.room, Room::Internet("dr5rs".into()));
        app.handle_event(key(KeyCode::Left));
        let internet_cursor = app.input.cursor();
        app.handle_event(key(KeyCode::Tab));
        assert_eq!(app.room, Room::Mesh);
        assert_eq!(app.input.value(), "");
        app.handle_event(Event::Paste("bluetooth".into()));
        app.handle_event(key(KeyCode::Tab));
        assert_eq!(app.input.value(), "mesh");
        assert_eq!(app.input.cursor(), internet_cursor);
        // Restored Internet draft submits only to Internet.
        app.handle_event(Event::Paste("!".into()));
        assert_eq!(
            app.handle_event(key(KeyCode::Enter)),
            Some(Action::Send {
                room: Room::Internet("dr5rs".into()),
                text: "mes!h".into(),
                nickname: "me".into()
            })
        );
        app.handle_event(key(KeyCode::Tab));
        assert_eq!(app.input.value(), "bluetooth");
        assert_eq!(
            app.handle_event(key(KeyCode::Enter)),
            Some(Action::Send {
                room: Room::Mesh,
                text: "bluetooth".into(),
                nickname: "me".into()
            })
        );
    }

    #[test]
    fn commands_restore_destination_drafts_and_join_only_after_acceptance() {
        let mut app = App::new("me".into(), Some("dr5rs".into()));
        app.handle_event(key(KeyCode::Tab));
        app.handle_event(Event::Paste("mesh draft".into()));
        app.handle_event(key(KeyCode::Tab));
        app.handle_event(Event::Paste("internet draft".into()));
        assert_eq!(submit(&mut app, "/mesh"), None);
        assert_eq!(app.input.value(), "mesh draft");
        assert_eq!(submit(&mut app, "/internet"), None);
        assert_eq!(app.input.value(), ""); // The command replaced this room's draft.
        app.handle_event(Event::Paste("location one".into()));
        assert_eq!(
            submit(&mut app, "/join u4pru"),
            Some(Action::Join("u4pru".into()))
        );
        assert_eq!(app.room, Room::Internet("dr5rs".into()));
        assert_eq!(app.geohash.as_deref(), Some("dr5rs"));
        app.join_channel("u4pru".into());
        assert_eq!(app.input.value(), "");
        app.handle_event(Event::Paste("location two".into()));
        app.join_channel("dr5rs".into());
        assert_eq!(app.input.value(), "");
        app.join_channel("u4pru".into());
        assert_eq!(app.input.value(), "location two");
        assert_eq!(
            app.handle_event(key(KeyCode::Enter)),
            Some(Action::Send {
                room: Room::Internet("u4pru".into()),
                text: "location two".into(),
                nickname: "me".into()
            })
        );
        assert_eq!(submit(&mut app, "/msg alice private"), None);
        assert_eq!(app.notice_text(), Some("No nearby peer named alice"));
    }

    fn peer(id: &str, nick: &str) -> bitchatd::PeerView {
        bitchatd::PeerView {
            id: id.into(),
            nickname: nick.into(),
            fingerprint: String::new(),
            direct: true,
            last_seen: 0,
        }
    }

    #[test]
    fn msg_opens_a_private_room_and_sends_there() {
        let mut app = App::new("me".into(), None);
        app.peers = vec![
            peer("a1b2c3d4e5f60718", "Alice"),
            peer("ffee000000000001", "bob"),
        ];
        let sent = submit(&mut app, "/msg alice hola  mundo");
        assert_eq!(
            sent,
            Some(Action::Send {
                room: Room::Private("a1b2c3d4e5f60718".into()),
                text: "hola  mundo".into(),
                nickname: "me".into()
            })
        );
        assert_eq!(app.room, Room::Private("a1b2c3d4e5f60718".into()));
        assert_eq!(app.room_label(&app.room), "@Alice");
        // Plain text in the private room stays private.
        assert_eq!(
            submit(&mut app, "otra"),
            Some(Action::Send {
                room: Room::Private("a1b2c3d4e5f60718".into()),
                text: "otra".into(),
                nickname: "me".into()
            })
        );
        // Open without text; ID prefix works too.
        assert_eq!(submit(&mut app, "/dm ffee0000"), None);
        assert_eq!(app.room, Room::Private("ffee000000000001".into()));
        // Tab cycles mesh → dms.
        app.handle_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        assert_eq!(app.room, Room::Mesh);
    }

    #[test]
    fn bare_at_nick_opens_the_room_and_is_never_sent() {
        let mut app = App::new("me".into(), None);
        app.peers = vec![peer("ee73fd26a8ed0e05", "ingemiDark07")];
        // The phone writes first: unread marker and a hint.
        app.apply(Update::Message(Message {
            id: "m1".into(),
            room: Room::Private("ee73fd26a8ed0e05".into()),
            author: "ee73fd26a8ed0e05".into(),
            nickname: "ingemiDark07".into(),
            text: "hola".into(),
            timestamp_ms: 1,
            mine: false,
        }));
        assert!(app.unread.contains("ee73fd26a8ed0e05"));
        assert!(app.notice_text().unwrap().contains("@ingemiDark07"));
        // What the user typed in #mesh: must switch, not broadcast.
        assert_eq!(submit(&mut app, "@ingemiDark07"), None);
        assert_eq!(app.room, Room::Private("ee73fd26a8ed0e05".into()));
        assert!(app.unread.is_empty());
        assert_eq!(app.messages().len(), 1);
        // Case-insensitive; unknown names are refused, not sent.
        app.switch_room(Room::Mesh);
        assert_eq!(submit(&mut app, "@INGEMIDARK07"), None);
        assert_eq!(app.room, Room::Private("ee73fd26a8ed0e05".into()));
        app.switch_room(Room::Mesh);
        assert_eq!(submit(&mut app, "@nadie"), None);
        assert_eq!(app.room, Room::Mesh);
        // The peer left Nearby: its open room still resolves by nickname.
        app.peers.clear();
        assert_eq!(submit(&mut app, "@ingemiDark07"), None);
        assert_eq!(app.room, Room::Private("ee73fd26a8ed0e05".into()));
        // A mention with text stays a normal public message.
        app.switch_room(Room::Mesh);
        assert_eq!(
            submit(&mut app, "@ingemiDark07 hola a todos"),
            Some(Action::Send {
                room: Room::Mesh,
                text: "@ingemiDark07 hola a todos".into(),
                nickname: "me".into()
            })
        );
    }

    #[test]
    fn nicknames_with_spaces_never_leak_to_public() {
        let mut app = App::new("me".into(), None);
        app.peers = vec![
            peer("a1b2c3d4e5f60718", "John Doe"),
            peer("0000111122223333", "John"),
        ];
        // The whole name opens the room, spaces and all.
        assert_eq!(submit(&mut app, "@John Doe"), None);
        assert_eq!(app.room, Room::Private("a1b2c3d4e5f60718".into()));
        app.switch_room(Room::Mesh);
        // Unknown multi-word @name: refused, not broadcast.
        assert_eq!(submit(&mut app, "@Jane Roe"), None);
        assert_eq!(app.notice_text(), Some("No nearby peer named Jane Roe"));
        // "John" + "Doe hola" or "John Doe" + "hola": refused as ambiguous.
        assert_eq!(submit(&mut app, "/msg John Doe hola"), None);
        assert!(app.notice_text().unwrap().contains("different peers"));
        // The sidebar form settles it.
        assert_eq!(
            submit(&mut app, "/msg John Doe·f60718 hola"),
            Some(Action::Send {
                room: Room::Private("a1b2c3d4e5f60718".into()),
                text: "hola".into(),
                nickname: "me".into()
            })
        );
        assert_eq!(
            submit(&mut app, "/msg john hey"),
            Some(Action::Send {
                room: Room::Private("0000111122223333".into()),
                text: "hey".into(),
                nickname: "me".into()
            })
        );
        // A mention of a known peer followed by text is a public message.
        app.switch_room(Room::Mesh);
        assert_eq!(
            submit(&mut app, "@John Doe que tal"),
            Some(Action::Send {
                room: Room::Mesh,
                text: "@John Doe que tal".into(),
                nickname: "me".into()
            })
        );
    }

    #[test]
    fn lookalike_nicknames_show_ids_and_need_them() {
        let mut app = App::new("me".into(), None);
        app.peers = vec![
            peer("aaaa00000000abc123", "Alice"),
            peer("bbbb00000000def456", "alice"),
        ];
        let real = Room::Private("aaaa00000000abc123".into());
        assert_eq!(app.room_label(&real), "@Alice·abc123");
        // Ambiguous: refused, with the way out.
        assert_eq!(submit(&mut app, "@alice"), None);
        assert!(app.notice_text().unwrap().contains("add the ID"));
        assert_eq!(app.room, Room::Mesh);
        // The label as shown, or the ID tail from the sidebar, both work.
        assert_eq!(submit(&mut app, "@Alice·abc123"), None);
        assert_eq!(app.room, real);
        app.switch_room(Room::Mesh);
        assert_eq!(
            submit(&mut app, "/msg def456 hola"),
            Some(Action::Send {
                room: Room::Private("bbbb00000000def456".into()),
                text: "hola".into(),
                nickname: "me".into()
            })
        );
        // A unique nickname keeps the short label.
        app.peers.pop();
        assert_eq!(app.room_label(&real), "@Alice");
    }

    #[test]
    fn private_messages_recovered_from_snapshot() {
        let mut app = App::new("me".into(), None);
        let mut snap = snapshot_with(&[]);
        snap.private = vec![
            bitchatd::PrivateMessage {
                id: "in1".into(),
                peer_id: "ee73fd26a8ed0e05".into(),
                nickname: "ingemiDark07".into(),
                text: "hola".into(),
                timestamp: 1,
                mine: false,
            },
            bitchatd::PrivateMessage {
                id: "out1".into(),
                peer_id: "ee73fd26a8ed0e05".into(),
                nickname: "ingemiDark07".into(),
                text: "que tal".into(),
                timestamp: 2,
                mine: true,
            },
        ];
        snap.dm_status = vec![("out1".into(), bitchatd::DmStatus::Delivered)];
        app.apply_mesh(snap.clone());
        app.apply_mesh(snap);
        assert!(app.unread.contains("ee73fd26a8ed0e05"));
        assert_eq!(app.dm_status["out1"], bitchatd::DmStatus::Delivered);
        assert_eq!(submit(&mut app, "@ingemiDark07"), None);
        assert_eq!(app.messages().len(), 2);
    }

    #[test]
    fn unicode_case_folding_cannot_crash_or_misroute() {
        let mut app = App::new("me".into(), None);
        app.peers = vec![
            peer("a1b2c3d4e5f60718", "İz"),
            peer("0000111122223333", "ana"),
        ];
        // 'İ' lowercases to two chars (3 bytes): used to slice mid-character.
        assert_eq!(
            submit(&mut app, "/msg İz hola"),
            Some(Action::Send {
                room: Room::Private("a1b2c3d4e5f60718".into()),
                text: "hola".into(),
                nickname: "me".into()
            })
        );
        app.switch_room(Room::Mesh);
        assert_eq!(submit(&mut app, "@İz"), None);
        assert_eq!(app.room, Room::Private("a1b2c3d4e5f60718".into()));
        app.switch_room(Room::Mesh);
        for odd in ["@İİİ x", "/msg İ x", "@ana İ", "/msg ana İstanbul"] {
            let _ = submit(&mut app, odd);
        }
        assert_eq!(strip_prefix_caseless("İz rest", "i\u{307}z"), Some(" rest"));
        assert_eq!(strip_prefix_caseless("ÄBC", "äb"), Some("C"));
        assert_eq!(strip_prefix_caseless("ab", "abc"), None);
    }

    #[test]
    fn greek_final_sigma_matches_and_never_misroutes() {
        let mut app = App::new("me".into(), None);
        app.peers = vec![
            peer("a1b2c3d4e5f60718", "ΑΣ B"),
            peer("0000111122223333", "ana"),
        ];
        // Whole-string lowercase gives ς, char folding σ: both must match.
        for typed in ["ΑΣ B hello", "ας b hello", "ασ b hello"] {
            assert_eq!(
                app.resolve_leading(typed),
                Ok(("a1b2c3d4e5f60718".to_string(), " hello")),
                "{typed}"
            );
        }
        // A peer named after the prefix used to receive the message.
        app.peers.push(peer("ffee000000000001", "ΑΣ"));
        assert!(app.resolve_leading("ΑΣ B hello").is_err());
        assert_eq!(app.resolve("ασ"), Ok("ffee000000000001".to_string()));
    }

    #[test]
    fn ambiguous_hex_id_says_so() {
        let mut app = App::new("me".into(), None);
        app.peers = vec![
            peer("aaaa000000000001", "Zed"),
            peer("aaaa000000000002", "Yan"),
        ];
        assert_eq!(submit(&mut app, "/msg aaaa hi"), None);
        assert!(
            app.notice_text()
                .unwrap()
                .contains("Several peer IDs match aaaa")
        );
    }

    #[test]
    fn a_spaced_nickname_cannot_swallow_a_shorter_one() {
        let mut app = App::new("me".into(), None);
        app.peers = vec![
            peer("a1b2c3d4e5f60718", "bob"),
            peer("ffee000000000001", "bob hello"),
        ];
        assert_eq!(submit(&mut app, "/msg bob hello world"), None);
        assert!(app.notice_text().unwrap().contains("different peers"));
        assert_eq!(app.room, Room::Mesh);
        // The sidebar form picks either one.
        assert_eq!(
            app.resolve_leading("bob·f60718 hello world"),
            Ok(("a1b2c3d4e5f60718".to_string(), " hello world"))
        );
        assert_eq!(
            app.resolve_leading("bob hello·000001 world"),
            Ok(("ffee000000000001".to_string(), " world"))
        );
        // Without a competing peer the spaced name still works.
        assert_eq!(
            app.resolve_leading("bob hi"),
            Ok(("a1b2c3d4e5f60718".to_string(), " hi"))
        );
    }

    #[test]
    fn a_nickname_cannot_hijack_another_peers_id() {
        let mut app = App::new("me".into(), None);
        // The attacker names itself after the victim's ID tail.
        app.peers = vec![
            peer("aaaa00000000abc123", "victim"),
            peer("bbbb00000000def456", "abc123"),
        ];
        assert_eq!(submit(&mut app, "/msg abc123 secreto"), None);
        assert!(app.notice_text().unwrap().contains("type more of the ID"));
        assert_eq!(app.room, Room::Mesh);
        // More of the ID settles it.
        assert_eq!(
            submit(&mut app, "/msg 00000000abc123 secreto"),
            Some(Action::Send {
                room: Room::Private("aaaa00000000abc123".into()),
                text: "secreto".into(),
                nickname: "me".into()
            })
        );
    }

    #[test]
    fn nicknames_with_the_separator_still_resolve() {
        let mut app = App::new("me".into(), None);
        app.peers = vec![peer("a1b2c3d4e5f60718", "a·b")];
        assert_eq!(submit(&mut app, "@a·b"), None);
        assert_eq!(app.room, Room::Private("a1b2c3d4e5f60718".into()));
    }

    #[test]
    fn clearing_a_private_room_sticks() {
        let mut app = App::new("me".into(), None);
        let mut snap = snapshot_with(&[]);
        snap.private = vec![bitchatd::PrivateMessage {
            id: "in1".into(),
            peer_id: "ee73fd26a8ed0e05".into(),
            nickname: "ingemiDark07".into(),
            text: "hola".into(),
            timestamp: 1,
            mine: false,
        }];
        app.apply_mesh(snap.clone());
        app.open_private("ee73fd26a8ed0e05".into());
        assert_eq!(
            submit(&mut app, "/clear"),
            Some(Action::Clear(Room::Private("ee73fd26a8ed0e05".into())))
        );
        app.switch_room(Room::Mesh);
        app.notice = None;
        app.apply_mesh(snap);
        assert!(app.unread.is_empty());
        assert!(app.notice_text().is_none());
        app.open_private("ee73fd26a8ed0e05".into());
        assert!(app.messages().is_empty());
    }

    #[test]
    fn dm_status_never_regresses() {
        let mut app = App::new("me".into(), None);
        app.apply(Update::DmStatus {
            id: "x".into(),
            status: bitchatd::DmStatus::Delivered,
        });
        app.apply(Update::DmStatus {
            id: "x".into(),
            status: bitchatd::DmStatus::Sent,
        });
        assert_eq!(app.dm_status["x"], bitchatd::DmStatus::Delivered);
    }

    #[test]
    fn internet_command_restores_destination_draft() {
        let mut app = App::new("me".into(), Some("dr5rs".into()));
        app.handle_event(Event::Paste("internet draft".into()));
        app.handle_event(key(KeyCode::Tab));
        assert_eq!(app.room, Room::Mesh);
        assert_eq!(submit(&mut app, "/internet"), None);
        assert_eq!(app.room, Room::Internet("dr5rs".into()));
        assert_eq!(app.input.value(), "internet draft");
    }

    #[test]
    fn draft_limit_refuses_switch_without_losing_unsent_text() {
        let mut app = App::new("me".into(), None);
        for i in 0..MAX_SAVED_DRAFTS {
            app.handle_event(Event::Paste(format!("unsent {i}")));
            app.join_channel(format!("u{i}"));
        }
        assert_eq!(app.drafts.len(), MAX_SAVED_DRAFTS);
        app.handle_event(Event::Paste("latest unsent".into()));
        app.join_channel("new".into());
        assert_eq!(app.input.value(), "latest unsent");
        assert_eq!(app.geohash.as_deref(), Some("u15"));
        assert!(app.notice_text().unwrap().contains("Draft limit"));
        // A switch to an already saved room frees its slot first.
        app.join_channel("u0".into());
        assert_eq!(app.input.value(), "unsent 1");
        assert_eq!(app.drafts.len(), MAX_SAVED_DRAFTS);
    }

    #[test]
    fn failed_send_restores_inactive_room_without_overwriting_existing_draft() {
        let mut app = App::new("me".into(), Some("dr5rs".into()));
        app.handle_event(key(KeyCode::Tab));
        app.apply(Update::SendFailed {
            room: Room::Internet("dr5rs".into()),
            text: "retry".into(),
            reason: "offline".into(),
        });
        assert_eq!(app.input.value(), "");
        assert!(app.notice_text().is_none());
        app.handle_event(key(KeyCode::Tab));
        assert_eq!(app.input.value(), "retry");
        assert!(app.notice_text().unwrap().contains("retry"));
        app.handle_event(key(KeyCode::Tab));
        app.apply(Update::SendFailed {
            room: Room::Internet("dr5rs".into()),
            text: "older".into(),
            reason: "offline".into(),
        });
        assert!(app.notice_text().is_none());
        app.handle_event(key(KeyCode::Tab));
        assert_eq!(app.input.value(), "retry");
        assert!(app.notice_text().unwrap().contains("older"));
        assert_eq!(app.failed_sends().count(), 2);
    }

    #[test]
    fn statuses_from_a_previous_geohash_do_not_replace_current_connection_state() {
        let mut app = App::new("me".into(), Some("dr5rs".into()));
        app.join_channel("u4pru".into());
        app.apply(Update::InternetStatus {
            geohash: Some("u4pru".into()),
            detail: "new connected".into(),
            connected: 1,
        });
        app.apply(Update::InternetStatus {
            geohash: Some("dr5rs".into()),
            detail: "old offline".into(),
            connected: 0,
        });
        app.apply(Update::InternetStatus {
            geohash: None,
            detail: "not joined".into(),
            connected: 0,
        });
        assert_eq!(app.internet_status, "new connected");
        assert_eq!(app.internet_connected, 1);
    }

    #[test]
    fn repeated_blocked_snapshots_do_not_hide_send_failures() {
        let mut app = App::new("me".into(), None);
        let snapshot = bitchatd::Snapshot {
            me: bitchatd::Me {
                peer_id: "id".into(),
                nickname: "me".into(),
                fingerprint: "fp".into(),
            },
            peers: Vec::new(),
            messages: Vec::new(),
            private: Vec::new(),
            dm_status: Vec::new(),
            settings: bitchatd::Settings::default(),
            radio: bitchatd::RadioStatus {
                state: bitchatd::RadioState::AdapterOff,
                ..Default::default()
            },
            version: "test",
        };
        app.apply_mesh(snapshot.clone());
        app.apply(Update::SendFailed {
            room: Room::Mesh,
            text: "unsent".into(),
            reason: "disk full".into(),
        });
        app.apply_mesh(snapshot);
        assert!(app.notice_text().unwrap().contains("disk full"));
        app.handle_event(key(KeyCode::Char('\u{202e}')));
        assert_eq!(app.input.value(), "unsent");
    }

    #[test]
    fn failed_send_history_is_bounded_and_cleared_per_room() {
        let mut app = App::new("me".into(), Some("dr5rs".into()));
        for i in 0..HISTORY_LIMIT + 2 {
            app.apply(Update::SendFailed {
                room: app.room.clone(),
                text: format!("unsent {i}"),
                reason: "offline".into(),
            });
        }
        assert_eq!(app.failed_sends.len(), HISTORY_LIMIT);
        assert_eq!(app.failed_sends.front().unwrap().text, "unsent 2");
        app.handle_event(key(KeyCode::Tab));
        app.apply(Update::SendFailed {
            room: Room::Mesh,
            text: "mesh unsent".into(),
            reason: "unavailable".into(),
        });
        assert_eq!(app.failed_sends().count(), 1);
        submit(&mut app, "/clear");
        assert_eq!(app.failed_sends().count(), 0);
        app.handle_event(key(KeyCode::Tab));
        assert_eq!(app.failed_sends().count(), HISTORY_LIMIT - 1);
    }

    #[test]
    fn clearing_a_room_removes_its_notice_but_keeps_global_notices() {
        let mut app = App::new("me".into(), None);
        app.apply(Update::SendFailed {
            room: Room::Mesh,
            text: "unsent".into(),
            reason: "offline".into(),
        });
        assert!(app.notice_text().unwrap().contains("unsent"));
        submit(&mut app, "/clear");
        assert!(app.notice_text().is_none());
        assert_eq!(app.failed_sends().count(), 0);

        app.apply(Update::Notice("Bluetooth unavailable".into()));
        submit(&mut app, "/clear");
        assert_eq!(app.notice_text(), Some("Bluetooth unavailable"));
    }

    #[test]
    fn typing_a_displayed_room_name_switches_instead_of_sending() {
        let mut app = App::new("me".into(), Some("dr5rs".into()));
        assert_eq!(submit(&mut app, "#mesh"), None);
        assert_eq!(app.room, Room::Mesh);
        assert_eq!(submit(&mut app, "#DR5RS"), None);
        assert_eq!(app.room, Room::Internet("dr5rs".into()));
        assert_eq!(
            submit(&mut app, "#somewhere else"),
            Some(Action::Send {
                room: Room::Internet("dr5rs".into()),
                text: "#somewhere else".into(),
                nickname: "me".into()
            })
        );
    }
}
