# [S] kuic holds a server's packets that arrive before their keys

## Goal

A kuic client that receives the server's Handshake or 1-RTT packet before the
Initial carrying the ServerHello, as when the server's first flight is split
across datagrams that reorder, holds a few of them and processes each once its
keys arrive, instead of dropping it and waiting for the server to resend. A
reordered first flight then costs no extra round trip and no loss on the
server's side. No public API or wire change.

## Plan

Ports [quinn-rs/quinn@3d5ea8ee](https://github.com/quinn-rs/quinn/commit/3d5ea8ee5adf0fc14fe8b5128c125cdefe9a710b),
found by the [quinn vendor sync](https://github.com/moq-dev/moq/pull/11594).
Today `packet_crypto::unprotect_header` drops a packet for a space with no keys
yet, and `Conn::handle_decode` (`rs/kuic/src/connection/mod.rs`) answers it with
`recover_crypto_early(Missing::Theirs)`, which resends the ClientHello so the
server resends its flight. Only 1-RTT packets that arrive after the Handshake
keys are buffered (`early_1rtt`).

- On the client, buffer a packet whose space is above the highest one with
  keys, capped at a few packets (upstream holds 4), each with its path, remote
  address, and ECN, and replay the buffered packets whose keys have arrived
  after each packet is handled.
- A replayed Handshake packet can complete the handshake and promote the
  connection to the many-path route (`Step::Promote`), so the rest of the
  buffer moves with it rather than being handled on the old route.
- Test: port upstream's `handshake_packet_before_initial`, delivering the
  server's Handshake packet before its Initial, and assert the client completes
  the handshake. Also add a seeded sim test with `Link::reorder` on the
  server-to-client path asserting handshake startup stays within one RTT
  (folded from [moq-dev/moq#12320](https://github.com/moq-dev/moq/issues/12320),
  seen during [moq-dev/moq#12308](https://github.com/moq-dev/moq/pull/12308)).
- Measure with `just bench-kuic count` since buffering sits on the per-packet
  receive path.

Decided 2026-12-18 (maintainer, `/quest-run`): ✅ buffer pre-key packets and
still trigger `recover_crypto_early` so a lost Initial recovers within one RTT
(rejected: buffer without recovering).

## Hosts

- linux - runs `just bench-kuic count`
- x86_64 - `just bench-kuic count` compares against x86_64 baselines

## Closes

- [#12320](https://github.com/moq-dev/moq/issues/12320)
