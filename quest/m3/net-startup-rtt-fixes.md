# [S] Eliminate extra startup RTTs and control-stream priority tie in moq-net

## Goal

Rust `moq-lite-07` non-routing endpoints send `ANNOUNCE_REQUEST` at 0 RTT without blocking on empty-token `AUTH_OK` or server `SETUP` (matching `js/net` and `draft-lcurley-moq-lite`), Rust IETF `SUBSCRIBE` sends immediately without waiting for server `SETUP`, and flat-priority transports rank `CONTROL_SEND_ORDER` strictly above rank-0 media groups.

Non-goals: changing wire formats, public `moq-net` APIs, or relay-to-relay routing setup semantics (`self.publish.routing == true`).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ plan unclaimed RTT and startup fixes alongside low-risk steady-state latency bugs (rejected: round trips only; full-stack latency program revisiting jitter-buffer and muxer defaults; drop).

Three defects in `rs/moq-net` (each with a deterministic unit or loopback test asserting RTT count or ordering):

1. **Rust `moq-lite-07` discovery regresses by +1 RTT (`rs/moq-net/src/lite/subscriber/route_stream.rs:209-217`)**: `RouteStream::poll_setup` blocks draining `wants` / sending `ANNOUNCE_REQUEST` on `self.publish.auth.poll_setup_answered`, `subscriber.poll_link_cost`, and `subscriber.peer_setup.poll_node` even when `!self.publish.routing` (a client endpoint that never declared a `Node ID` and cannot exchange routes). By contrast, JS `moq-lite-07` (`js/net/src/lite/routed.ts:251-272, 555-556`) and Rust `moq-lite-05/06` (`rs/moq-net/src/lite/subscriber.rs:2666-2715`) pipeline `ANNOUNCE_REQUEST` immediately at 0 RTT and read `link_cost` only when the first `ANNOUNCE_START` arrives. For `!self.publish.routing`, pipeline `ANNOUNCE_REQUEST` immediately at 0 RTT (keeping `poll_setup_answered` gating outbound `ANNOUNCE_START` publishing only; servers already enforce the connection credential before answering). Caused by [moq-dev/moq#8835](https://github.com/moq-dev/moq/pull/8835) and [moq-dev/moq#8987](https://github.com/moq-dev/moq/pull/8987).
2. **Rust IETF `SUBSCRIBE` waits 1 RTT for server `SETUP` (`rs/moq-net/src/ietf/subscriber.rs:3908-3911`)**: `OnceStep::Write` waits on `peer_setup.poll_get()` solely to capture `peer.flate` into `Sent`, which is only inspected when `SUBSCRIBE_OK` arrives (`rs/moq-net/src/ietf/subscriber.rs:4436`). Send `SUBSCRIBE` immediately without waiting for `peer_setup` and read `peer.flate` when `SUBSCRIBE_OK` is processed.
3. **Flat-transport `CONTROL_SEND_ORDER` tie (`rs/moq-net/src/coding/stream.rs:17-25`)**: `CONTROL_SEND_ORDER = 255` ties with rank-0 media groups (`u8::MAX - 0 = 255`) on transports without `SendGroup`. Raise `CONTROL_SEND_ORDER` to `256` and `TRACK_INFO_SEND_ORDER` to `257` (or keep media strictly below control) so `SUBSCRIBE_UPDATE`, `ANNOUNCE`, and `GOAWAY` strictly preempt media under congestion.

Public API: none. Wire: none.

## Related

- [Emit server 0.5-RTT HTTP/3 SETTINGS in kuic and moq-tokio](/quest/m4/webtransport-half-rtt-settings.md) - removes the remaining native WebTransport startup RTT
- [Measure known-path viewer joins independently of full discovery in the relay mesh bench](/quest/m4/perf/mesh-known-path-join.md) - measures join vs discovery cost
