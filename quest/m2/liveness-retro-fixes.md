# [S] Fix idle-timer reset, qmux-00 ping_interval, and drain_route cost

## Goal

Version Negotiation and Retry packets no longer reset the idle timer of an established `kuic` connection, `qmux-00` WebSockets honor `ping_interval` (even without `idle_timeout`) and wake blocked drivers on shortened deadlines, and `ietf::subscriber::drain_route` stores draining state on the route without rewriting every advert on each wake.

Non-goals: merging `qmux` timers across transports (tracked in [qmux-consolidation/core](/quest/m4/qmux-consolidation/core.md)); binding default reporting for `idle_timeout` (tracked in [ffi-idle-timeout-unset](/quest/m2/ffi-idle-timeout-unset.md)).

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10279](https://github.com/moq-dev/moq/issues/10279)): ✅ land in `m2` before the `0.22.0` cut, since all three findings are regressions from [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) and [moq-dev/moq#9838](https://github.com/moq-dev/moq/pull/9838) (pulled into `0.22.0` for liveness and stale-route demotion), including a peer-reachable idle-timer keep-alive bypass and broken WebSocket `ping_interval`.

Caused by:
- [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) - removed `Timer::Silent` (exposing Version Negotiation / Retry idle-timer resets on established connections) and dropped `ping_interval` updates on `qmux-00` WebSockets and blocked `qmux` drivers (found by retroactive Codex review in [moq-dev/moq#10288](https://github.com/moq-dev/moq/pull/10288)).
- [moq-dev/moq#9838](https://github.com/moq-dev/moq/pull/9838) - rewrote every `PUBLISH_NAMESPACE` advert on every `drain_route` wake in `rs/moq-net/src/ietf/subscriber.rs` (found by retroactive Codex review).

Fixes (each with a paused-clock regression test):
1. **Established QUIC idle-timer reset (`rs/kuic/src/connection/mod.rs:2690-2700`)**: reset the idle timer only when `packet.is_some()` or the connection is still handshaking, so spoofed Version Negotiation or Retry packets cannot keep a dead established session alive.
2. **`qmux` deadline wake and `qmux-00` WebSocket `ping_interval`**:
   - In `rs/qmux/src/driver.rs:319-333,395-399` and `rs/kuic/src/connection/mux/mod.rs:557-561`: register a deadline-change waiter on every driver step and wake it from `set_limits` so a blocked/unflushed driver picks up a shortened `ping_interval` immediately.
   - In `rs/qmux/src/transport/websocket.rs:45-56` and `rs/qmux/src/session.rs:251-259`: schedule WebSocket Pings whenever either `ping_interval` or `idle_timeout` is set (keeping the close deadline optional), and propagate `Session::set_limits` changes to the WebSocket transport so it matches `rs/qmux/src/config.rs:59-62`.
3. **`ietf::subscriber::drain_route` cost (`rs/moq-net/src/ietf/subscriber.rs:3171-3188,3310-3313`)**: keep the draining bit on `entry.route` only and copy it onto adverts in `attach` and in the `stop_announce` restore, eliminating O(`max_streams`) per-wake rewrites on repeated `PUBLISH_NAMESPACE` streams for one path.

Public API: none. Wire: none.

## Closes

- [#10279](https://github.com/moq-dev/moq/issues/10279)

## Related

- [Report idle timeout as unset in binding defaults](/quest/m2/ffi-idle-timeout-unset.md) - sibling `#10130` follow-up
- [QMux core consolidation](/quest/m4/qmux-consolidation/core.md) - touches the same QMux timers after `0.22.0`
