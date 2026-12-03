# bitchat-linux

A Rust/Ratatui terminal client for [BitChat](https://bitchat.free), with Bluetooth mesh and internet location channels.

Unofficial and experimental. **Public chat is unencrypted.** Direct messages over the Bluetooth mesh are end-to-end encrypted with Noise XX, wire-compatible with the iOS and Android apps.

> Fork of [jfrader/bitchat-linux](https://github.com/jfrader/bitchat-linux) that adds encrypted mesh DMs (`/msg`). All credit for the original client goes to its author.

## Build and run

Requires Linux, Rust 1.88+, `pkg-config` and D-Bus development headers (`libdbus-1-dev` on Debian/Ubuntu). Bluetooth needs BlueZ and an adapter with LE central and peripheral support.

```sh
git clone https://github.com/jfrader/bitchat-linux.git
cd bitchat-linux
cargo run --release --locked -p bitchat-linux -- --nickname alice
```

Optional: install the command with `cargo install --locked --path crates/bitchat-linux`.

## Bluetooth

Enable the adapter before starting:

```sh
rfkill unblock bluetooth
bluetoothctl power on
```

Open the phone's **Mesh** channel nearby. The terminal starts in `#mesh`; `/mesh` returns to it.

## Internet

Enter `/join <geohash>` using the same geohash as the phone. No location is detected automatically. Relays are selected from BitChat's relay directory; both clients must share a relay.

Diagnostics: `BITCHAT_LOG=/tmp/bitchat.log bitchat-linux` writes debug logs (handshakes, relays) to a file; `RUST_LOG` overrides the filter.

Startup options: `--geohash <geohash>`, repeatable `--relay <url>`, and `--no-bluetooth`. Use `--help` for all options.

## Controls

| Key / command | Action |
| --- | --- |
| Enter | Send to the selected room |
| Tab | Switch between mesh and internet |
| PgUp / PgDn | Scroll messages |
| F1 or `/help` | Show commands |
| Esc | Close help or clear the draft |
| Ctrl-C / `/quit` | Quit and stop both transports |
| `/mesh`, `/internet`, `#mesh`, `#<geohash>` | Select a room |
| `/msg <nick> [text]`, `/dm` | Encrypted direct message (opens an `@nick` room) |
| `/nick <name>` | Set nickname |
| `/radio auto\|balanced\|saver\|off` | Set Bluetooth radio mode |
| `/clear` | Clear the selected room's local history |
| `//text` | Send text beginning with `/` |

## Direct messages

`/msg <nickname> [text]` (or `/dm`) opens an `@nickname` room with a peer you can see in the sidebar and sends the text there; typing just `@nickname` opens the room without sending anything. Nicknames may contain spaces. When two peers share a nickname their rooms show the end of the peer ID (`@alice·abc123`): type it like that, or use the 4+ hex characters shown in the sidebar (if those also spell someone's nickname, type more of the ID). If a nickname with spaces could also be read as a shorter nickname plus text (`bob hello world` with peers `bob` and `bob hello`), `/msg` refuses and asks for the `nick·<id>` form. An `@name` that matches nobody is refused, never broadcast; `@name text` for a known peer is an ordinary public mention. Everything typed in an `@` room stays private; Tab cycles through `#mesh`, `#<geohash>` and open `@` rooms, and rooms with unread messages show `•`.

How it works, matching the phone apps (see BitChat's [WHITEPAPER](https://github.com/permissionlesstech/bitchat/blob/main/WHITEPAPER.md) §5.1):

- `Noise_XX_25519_ChaChaPoly_SHA256` handshake with the same Curve25519 key your peer ID is derived from; the remote key must match the sender's peer ID and its announce.
- Transport frames carry a 4-byte nonce prefix with a 1024-message replay window, so out-of-order mesh delivery still decrypts.
- Payloads are typed (`0x01` message, `0x02` read, `0x03` delivered); we answer every message with a delivery ack. Marks after your messages: `…` sending, `✓` sent, `✓✓` delivered, `✗` failed.
- If both sides start a handshake at once, the lower peer ID keeps the initiator role (as iOS does).
- Undecryptable or replayed ciphertext is dropped without touching a working session; ciphertext that overtakes the last handshake message is held for 20 s; an unauthenticated re-initiation can't stop us from sending.
- Every message stays queued until the peer acknowledges it. A phone that restarted has lost its session (Android doesn't repair that itself), so with no ack we re-handshake and resend after 15, 30 and 45 s, then mark the message failed (about 2½ minutes, longer than iOS's 60 s rollback cooldown). Receivers drop duplicates by message ID.
- Handshakes are rate-limited like iOS: at most 10 handshake messages per peer per minute (iOS counts each incoming message, so one initiation costs 2), and at most 30 per minute started by others; a flood of strangers can't block or fail our own messages.
- Android's favorite notices (`[FAVORITED]:…`) are acknowledged, not shown.

Not yet: Nostr DMs, offline couriers (Noise X + prekeys), read receipts, private files, groups and verification. Messages are limited to 255 bytes (the wire format's one-byte length). Direct messages are kept in memory only (the last 500), never on disk.

## Limits and data

`/dm` and `/msg` never fall back to the public room: an unknown peer is an error. A mesh message with no connected peers is not confirmed delivered. A relay acknowledgement is not a read receipt. Phone proof-of-work filters may hide unmined internet messages.

Recent failed sends appear as **Not sent** in their room for the current session. They are not retried automatically.

Keys live under `$XDG_DATA_HOME/bitchat-linux` (default `~/.local/share/bitchat-linux`); mesh settings and history under `$XDG_STATE_HOME/bitchat-linux` (default `~/.local/state/bitchat-linux`). Override with `--data-dir` and `--state-dir`. Keys are private files, not encrypted at rest. Nearby devices can observe mesh identities; internet relays can read public messages.

## Development

```sh
make check
make build
```

MIT licensed. Bluetooth backend: [derekross/omarchy-bitchat](https://github.com/derekross/omarchy-bitchat). Relay data: [permissionlesstech/georelays](https://github.com/permissionlesstech/georelays), also MIT. The terminal client needs neither Omarchy nor the optional `bitchatd`/`bitchatctl` programs.
