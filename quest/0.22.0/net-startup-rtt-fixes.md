# [S] Eliminate extra startup RTTs in moq-net discovery and IETF subscribe

## Goal

Rust `moq-lite-07` non-routing endpoints with an empty setup token send `ANNOUNCE_REQUEST` at 0 RTT without blocking on empty-token `AUTH_OK` or server `SETUP` (matching `js/net` and `draft-lcurley-moq-lite`), and Rust IETF `SUBSCRIBE` sends immediately without waiting for server `SETUP`.

Non-goals: changing wire formats, public `moq-net` APIs, relay-to-relay routing setup semantics (`self.publish.routing == true`), scoped-token auth admission ordering, or `CONTROL_SEND_ORDER` (intentionally tied with rank-0 media in `rs/moq-net/src/coding/stream.rs:17-20` so announce floods do not starve top media groups).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ plan unclaimed RTT and startup fixes alongside low-risk steady-state latency bugs (rejected: round trips only; full-stack latency program revisiting jitter-buffer and muxer defaults; drop).

Two defects in `rs/moq-net` (each with a deterministic unit or loopback test asserting RTT count):

1. **Rust `moq-lite-07` discovery regresses by +1 RTT (`rs/moq-net/src/lite/subscriber/route_stream.rs:209-217`)**: `RouteStream::poll_setup` blocks draining `wants` / sending `ANNOUNCE_REQUEST` on `self.publish.auth.poll_setup_answered`, `subscriber.poll_link_cost`, and `subscriber.peer_setup.poll_node` even when `!self.publish.routing` (a client endpoint that never declared a `Node ID` and cannot exchange routes) and the session has no setup token. By contrast, JS `moq-lite-07` (`js/net/src/lite/routed.ts:255-276, 560-563`) and Rust `moq-lite-05/06` (`rs/moq-net/src/lite/subscriber.rs:2707-2749`) pipeline `ANNOUNCE_REQUEST` immediately at 0 RTT and read `link_cost` only when the first `ANNOUNCE_START` arrives. For `!self.publish.routing` sessions with an empty setup token (no scoped JWT whose grant `Routed::new` needs from `subscriber.auth.permit(Subscribe).granted_regions()`), pipeline `ANNOUNCE_REQUEST` immediately at 0 RTT (keeping `poll_setup_answered` gating non-empty setup tokens and outbound `ANNOUNCE_START` publishing). Caused by [moq-dev/moq#8835](https://github.com/moq-dev/moq/pull/8835) and [moq-dev/moq#8987](https://github.com/moq-dev/moq/pull/8987).
2. **Rust IETF `SUBSCRIBE` waits 1 RTT for server `SETUP` (`rs/moq-net/src/ietf/subscriber.rs:3977-3980`)**: `OnceStep::Write` waits on `peer_setup.poll_get()` solely to capture `peer.flate` into `Sent`, which is only inspected when `SUBSCRIBE_OK` arrives (`rs/moq-net/src/ietf/subscriber.rs:4521`). Send `SUBSCRIBE` immediately without waiting for `peer_setup` and read `peer.flate` when `SUBSCRIBE_OK` is processed.

Public API: none. Wire: none.

## Related

- [Emit server 0.5-RTT HTTP/3 SETTINGS in moq-tokio and kuic](/quest/0.22.x/webtransport-half-rtt-settings.md) - removes the remaining native WebTransport startup RTT
- [Measure known-path viewer joins independently of full discovery in the relay mesh bench](/quest/m4/perf/mesh-known-path-join.md) - measures join vs discovery cost

## Required

- [Fetch the missing final group for live readers](/quest/0.22.0/late-tail-history-live-race.md) - pipelining discovery exposes the race on the default schedule.
