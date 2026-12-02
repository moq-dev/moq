# [S] kuic's packet protection takes a path ID

## Goal

kuic's crate-private `PacketKey` seals and opens with a path ID, dispatching
path 0 to rustls's single-path methods and other paths to the per-path
ones, and its rustls configs report whether every TLS 1.3 suite can seal
per path. Every connection still passes path 0, so nothing on the wire
changes.

## Plan

Split out of [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)
(see [the epic](/quest/m3/quic-multipath/README.md)). Lift from its head
`540565525`:

- `crypto.rs`: `PacketKey::{encrypt, decrypt}` taking a `path::Id`, and
  `multipath()` on the client and server config traits.
- `crypto/rustls.rs`: the `OnceLock<bool>` probe on `QuicClientConfig` and
  `QuicServerConfig`, so building a handshake never pays for it (PR 9897
  measured 12% on the handshake before that), and the path-0 dispatch.
- `fuzz/plaintext.rs`, `PartialEncode::finish` taking the path, and call
  sites passing path 0, with `tests/util.rs` wrapping its test providers in
  `per_path`.

`PartialDecode::duplicate` stays with the protocol.

Add unit tests: `multipath()` is true for moq-crypto's provider and false
for bare rind-rustls; a key seals and opens on path 3 and refuses a packet
sealed for another path. Count `endpoint_tls/*` and the counted rows
against the merge-base: at most 1% over.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Required

- [Per-path keys in moq-crypto](/quest/m3/quic-multipath/path-nonce.md) - the keys this dispatches to
- [The frame codecs](/quest/m3/quic-multipath/frames.md) - `path::Id`
