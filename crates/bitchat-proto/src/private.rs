//! Typed payloads carried inside `noiseEncrypted` packets (iOS
//! `NoisePayloadType`, `PrivateMessagePacket`, `BLENoisePayloadFactory`).
//!
//! The first plaintext byte names the payload type, so relays can't tell a
//! message from a receipt.

/// Longest private message content on the wire (one-byte TLV length).
pub const MAX_CONTENT_BYTES: usize = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PayloadType {
    PrivateMessage = 0x01,
    ReadReceipt = 0x02,
    Delivered = 0x03,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Payload {
    Message {
        id: String,
        content: String,
    },
    Delivered(String),
    Read(String),
    /// A type we don't handle (groups, files, voice, verification, …).
    Other(u8),
}

const TLV_MESSAGE_ID: u8 = 0x00;
const TLV_CONTENT: u8 = 0x01;

fn typed(t: PayloadType, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + body.len());
    out.push(t as u8);
    out.extend_from_slice(body);
    out
}

/// `0x01 | TLV(0x00 id) TLV(0x01 content)`; `None` if a field exceeds 255 bytes.
pub fn message(id: &str, content: &str) -> Option<Vec<u8>> {
    let (id, content) = (id.as_bytes(), content.as_bytes());
    if id.len() > 255 || content.len() > MAX_CONTENT_BYTES {
        return None;
    }
    let mut body = Vec::with_capacity(4 + id.len() + content.len());
    body.extend_from_slice(&[TLV_MESSAGE_ID, id.len() as u8]);
    body.extend_from_slice(id);
    body.extend_from_slice(&[TLV_CONTENT, content.len() as u8]);
    body.extend_from_slice(content);
    Some(typed(PayloadType::PrivateMessage, &body))
}

pub fn delivered(message_id: &str) -> Vec<u8> {
    typed(PayloadType::Delivered, message_id.as_bytes())
}

pub fn read_receipt(message_id: &str) -> Vec<u8> {
    typed(PayloadType::ReadReceipt, message_id.as_bytes())
}

pub fn decode(plaintext: &[u8]) -> Option<Payload> {
    let (&t, body) = plaintext.split_first()?;
    match t {
        0x01 => decode_message(body),
        0x02 => Some(Payload::Read(String::from_utf8(body.to_vec()).ok()?)),
        0x03 => Some(Payload::Delivered(String::from_utf8(body.to_vec()).ok()?)),
        other => Some(Payload::Other(other)),
    }
}

fn decode_message(mut body: &[u8]) -> Option<Payload> {
    let (mut id, mut content) = (None, None);
    // iOS reads with `allowTrailingHeaderRemainder`: a dangling partial
    // header ends the list; a truncated value or unknown type is malformed.
    while body.len() >= 2 {
        let (t, len) = (body[0], body[1] as usize);
        let value = body.get(2..2 + len)?;
        let s = String::from_utf8(value.to_vec()).ok()?;
        match t {
            TLV_MESSAGE_ID => id = Some(s),
            TLV_CONTENT => content = Some(s),
            _ => return None,
        }
        body = &body[2 + len..];
    }
    Some(Payload::Message {
        id: id?,
        content: content?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_layout_matches_ios() {
        let m = message("AB", "hi").unwrap();
        assert_eq!(m, vec![0x01, 0x00, 2, b'A', b'B', 0x01, 2, b'h', b'i']);
        assert_eq!(
            decode(&m),
            Some(Payload::Message {
                id: "AB".into(),
                content: "hi".into()
            })
        );
    }

    #[test]
    fn receipts_and_limits() {
        assert_eq!(
            decode(&delivered("X")),
            Some(Payload::Delivered("X".into()))
        );
        assert_eq!(decode(&read_receipt("Y")), Some(Payload::Read("Y".into())));
        assert_eq!(decode(&[0x22, 1, 2]), Some(Payload::Other(0x22)));
        assert!(message("id", &"a".repeat(256)).is_none());
        assert!(message("id", &"a".repeat(255)).is_some());
        // Truncated value, unknown TLV, missing content.
        assert_eq!(decode(&[0x01, 0x00, 5, b'a']), None);
        assert_eq!(decode(&[0x01, 0x07, 1, b'a']), None);
        assert_eq!(decode(&[0x01, 0x00, 1, b'a']), None);
        // Trailing partial header is tolerated.
        assert!(decode(&[0x01, 0x00, 1, b'a', 0x01, 1, b'b', 0x09]).is_some());
    }
}
