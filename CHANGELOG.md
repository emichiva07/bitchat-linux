# Changelog

## Unreleased

- Third review pass: per-peer handshake budget counts messages as iOS does (initiation = 2); `/msg` refuses a spaced nickname that also reads as a shorter one plus text; Greek final sigma matches either way; clearer error when several IDs share a prefix.
- Harden encrypted DMs after an adversarial review against the iOS and Android sources: resend until acknowledged (recovers phones that lost their session), keep sessions on bad ciphertext, buffer ciphertext that beats message 3, 32-word replay ring, bounded handshakes from any path, receipts only from the recipient, hide Android favorite notices.
- TUI: `@name` (spaces allowed) opens a private room and is never broadcast; lookalike nicknames show the ID tail; ID matching by the tail the sidebar shows; private messages survive event lag via the snapshot.
- Add end-to-end encrypted direct messages over the Bluetooth mesh: Noise XX sessions wire-compatible with iOS/Android (4-byte nonce prefix, replay window, crossed-handshake tie-break), typed payloads with delivery acks, `/msg` / `/dm` with `@nickname` rooms and delivery marks.
- Add a standalone Ratatui client for public BitChat Bluetooth mesh and Nostr location channels.
- Add nickname and radio controls, independent transport status, scrollback and failed-send feedback.
- Keep failed sends visible per room and report Bluetooth history-write errors.
- Name the radio state in the status line (`searching`, `1 link`, `N links`) and accept `#mesh` / `#<geohash>` as room switches.
- Render the chat log as an IRC-style column (time, right-aligned nickname, aligned text); mute borders, labels and hints.
