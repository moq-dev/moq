# [M] Receive timestamps over multipath (PATH_ACK_RECEIVE_TIMESTAMPS)

## Goal

`kuic`'s multipath route (`Conn<Many>`) supports `PATH_ACK_RECEIVE_TIMESTAMPS` from `draft-ietf-quic-receive-ts` independently in each direction whenever the peer requests receive timestamps, lifting the client fail-loud guard and server `Conn<Many>` suppression against combining `max_paths` and `receive_timestamps` so bonded cellular uplinks get per-path forward-delay queue detection with any controller that requests timestamps (such as `Gcc` and `Scream` from [Realtime uplink congestion control](/quest/0.24/quic-realtime.md)). The single-path route (`Conn<One>`) stays unchanged in layout and instruction count.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ track `PATH_ACK_RECEIVE_TIMESTAMPS` in `0.24` while the multipath protocol ([the many-path route](https://github.com/moq-dev/moq/pull/11208)) fails loud on client configs combining `max_paths` + `receive_timestamps` and suppresses `receive_timestamps` per connection on server `Conn<Many>` until per-path timestamped ACKs exist (rejected: failing loud on server endpoint configs; failing loud with no follow-up; silently allowing clients to combine both).

Guidance:

- Build on the receive-side `PATH_ACK_RECEIVE_TIMESTAMPS` decoding that [the many-path route](https://github.com/moq-dev/moq/pull/11208) plans (it already handles incoming ACK ranges for rolling-upgrade compatibility) by adding timestamp extraction, send-side `PATH_ACK_RECEIVE_TIMESTAMPS` encoding, and full fuzz coverage on `Conn<Many>` per `draft-ietf-quic-receive-ts`, keeping a per-path `receive_timestamps::Log` behind the many-path route so `Conn<One>` pays zero memory or per-packet cost.
- Evaluate each endpoint's `max_receive_timestamps_per_ack` request independently once multipath is bilaterally negotiated: a peer that did not request timestamps itself still sends `PATH_ACK_RECEIVE_TIMESTAMPS` to a peer that did (for example a `Gcc` uplink to a relay running `Kbr`).
- Feed decoded per-path receive timestamps to that path's congestion controller via `kongest::Acked::received`.
- Lift the client-side fail-loud validation error that `Endpoint::connect` applies to a `kuic::client::Config` and that rejects `max_paths > 0` with `receive_timestamps.is_some()`, remove the `Conn<Many>` promotion drop of `receive_timestamps::Log` in `kuic`, and remove the client `max_paths > 0` skip in `moq-tokio` and `moq-uring` so `kongest::Factory::receive_timestamps` applies uniformly on multipath connections too.
- Verify on the seeded multipath sim (asymmetric cellular + Wi-Fi uplink with downlink ACK jitter on one path, plus one-way timestamp requests where only the publisher requests timestamps) and extend frame and connection fuzz targets.
- Measure under `just bench-kuic count` per `rs/kuic/AGENTS.md` confirming `Conn<One>` stays within the 1% bound.

Public API: additive (lifts the client `max_paths` + `receive_timestamps` config validation refusal). Wire: QUIC transport extension (`PATH_ACK_RECEIVE_TIMESTAMPS`), where multipath is bilaterally negotiated and each direction emits timestamped `PATH_ACK` frames independently whenever the peer advertises `max_receive_timestamps_per_ack`.

## Related

- [kuic opens multipath to its users](/quest/m3/quic-multipath/path-api.md) - the multipath protocol's public API, after the `Conn<Many>` route, the path lifecycle, and [failover](https://github.com/moq-dev/moq/pull/11395) (linked under `Related` only because `0.24` sorts ahead of legacy `m3` in `comparePaths`; `0.24` requires `0.23` -> `0.22.0` -> `resplit-milestones`, which promotes this to `Required` when it moves `path-api.md`, a breaking piece, into `0.23`)
- [Realtime uplink congestion control](/quest/0.24/quic-realtime.md) - adds `kongest::Factory::receive_timestamps`, whose multipath skip this lifts
