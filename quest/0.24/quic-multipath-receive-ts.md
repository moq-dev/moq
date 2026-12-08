# [M] Receive timestamps over multipath (PATH_ACK_RECEIVE_TIMESTAMPS)

## Goal

`kuic`'s multipath route (`Conn<Many>`) supports `PATH_ACK_RECEIVE_TIMESTAMPS` from `draft-ietf-quic-receive-ts`, lifting the fail-loud `transport::Config` guard against combining `max_paths` and `receive_timestamps` so bonded cellular uplinks and multipath `Kbr` sessions get per-path forward-delay queue detection. The single-path route (`Conn<One>`) stays unchanged in layout and instruction count.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ track `PATH_ACK_RECEIVE_TIMESTAMPS` in `0.24` so multipath `core.md` fails loud on `max_paths` + `receive_timestamps` until per-path timestamped ACKs exist (rejected: failing loud with no follow-up; silently dropping `receive_timestamps` on `Conn<Many>`).

Guidance:

- Implement `PATH_ACK_RECEIVE_TIMESTAMPS` frame encoding, decoding, and fuzz coverage on `Conn<Many>` per `draft-ietf-quic-receive-ts`, keeping a per-path `receive_timestamps::Log` behind the many-path route so `Conn<One>` pays zero memory or per-packet cost.
- Feed decoded per-path receive timestamps to that path's congestion controller via `kongest::Acked::received`.
- Lift the fail-loud validation error in `kuic::transport::Config` that rejects `max_paths > 0` with `receive_timestamps.is_some()`, and remove the `max_paths == 0` guard in `moq-tokio` and `moq-uring`'s `CongestionControl::Kbr` auto-enable wiring.
- Verify on the seeded multipath sim (asymmetric cellular + Wi-Fi uplink with downlink ACK jitter on one path, checking that forward-delay detection reacts on the congested path without disturbing the clean path) and extend frame and connection fuzz targets.
- Measure under `just bench-kuic count` per `rs/kuic/AGENTS.md` confirming `Conn<One>` stays within the 1% bound.

Public API: additive (lifts the `max_paths` + `receive_timestamps` config validation refusal). Wire: QUIC transport extension (`PATH_ACK_RECEIVE_TIMESTAMPS`), negotiated only when both endpoints advertise both multipath and `receive-ts`.

## Required

- [Graduate BBR3 delay bound and auto receive-ts on KBR](/quest/0.22.x/quic-kbr-receive-ts.md) - KBR's auto-enabled `receive_timestamps` wiring that this extends to multipath

## Related

- [kuic carries one connection over several paths](/quest/m3/quic-multipath/core.md) - `Conn<Many>` route and initial fail-loud config guard (moves ahead of `0.24` under `resplit-milestones`)
