# [M] Receive timestamps over multipath (PATH_ACK_RECEIVE_TIMESTAMPS)

## Goal

`kuic`'s multipath route (`Conn<Many>`) supports `PATH_ACK_RECEIVE_TIMESTAMPS`
from `draft-ietf-quic-receive-ts` independently in each direction whenever the
peer requests receive timestamps, lifting the client fail-loud guard and server
`Conn<Many>` suppression against combining `max_paths` and
`receive_timestamps`. Bonded cellular and Wi-Fi uplinks get per-path
forward-delay queue detection with controllers that request timestamps (`Gcc`
and `Scream` in `rs/kongest`). The single-path route (`Conn<One>`) stays
unchanged in layout and instruction count.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`) and promoted into `0.23.x` on
2026-12-31 (maintainer, `/quest-plan`): ✅ implement
`PATH_ACK_RECEIVE_TIMESTAMPS` on `Conn<Many>` so real-time controllers (`Gcc`
and `Scream`) work with multipath without disabling receive timestamps.

Guidance:

- Build on the receive-side `PATH_ACK_RECEIVE_TIMESTAMPS` decoding already in
  `rs/kuic/src/frame.rs` (which currently parses ACK ranges and drops
  timestamps for rolling-upgrade compatibility) by adding timestamp extraction,
  send-side `PATH_ACK_RECEIVE_TIMESTAMPS` encoding, and full fuzz coverage on
  `Conn<Many>` per `draft-ietf-quic-receive-ts`. Keep a per-path
  `receive_timestamps::Log` inside the many-path route so `Conn<One>` pays zero
  memory or per-packet cost.
- Evaluate each endpoint's `max_receive_timestamps_per_ack` request
  independently once multipath is bilaterally negotiated: a peer that did not
  request timestamps itself still sends `PATH_ACK_RECEIVE_TIMESTAMPS` to a peer
  that did (for example a `Gcc` uplink to a relay running `Kbr`).
- Feed decoded per-path receive timestamps to that path's congestion controller
  via `kongest::Acked::received`.
- Lift the client-side fail-loud validation error in `rs/kuic/src/endpoint.rs`
  that rejects `max_paths.is_some()` with `receive_timestamps.is_some()`,
  remove the `self.receive_timestamps = None` drop in `Conn<One>::into_many`
  (`rs/kuic/src/connection/multipath.rs`), clean up the stale `quest/0.24`
  comments in `rs/kuic/src/frame.rs` and `rs/kuic/src/connection/multipath.rs`,
  and remove any client `max_paths > 0` timestamp skip in `moq-tokio` or
  `moq-uring` if [client-linux](/quest/0.23.x/quic-multipath/client-linux.md)
  landed first.
- Verify on the seeded multipath sim (asymmetric cellular + Wi-Fi uplink with
  downlink ACK jitter on one path, plus one-way timestamp requests where only
  the publisher requests timestamps) and extend frame and connection fuzz
  targets.
- Measure under `just bench-kuic count` per `rs/kuic/AGENTS.md`, explaining every
  row that rose.

Public API: additive (lifts the client `max_paths` + `receive_timestamps`
config validation refusal). Wire: QUIC transport extension
(`PATH_ACK_RECEIVE_TIMESTAMPS`), emitted independently per direction whenever
multipath is negotiated and the peer advertises `max_receive_timestamps_per_ack`.

## Required

- [Realtime uplink congestion control](/quest/0.23.x/quic-realtime.md) - graduates `Gcc`/`Scream` out of `kongest`'s `lab` feature and adds `kongest::Factory::receive_timestamps` so multipath receive timestamps have shipped consumers in `moq-tokio` and `moq-uring`

## Related

- [moq-tokio and moq publish open extra paths on Linux](/quest/0.23.x/quic-multipath/client-linux.md) - removes any temporary client timestamp skip if that quest lands first
