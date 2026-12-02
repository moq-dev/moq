# [S] Session liveness after the re-review: idle resets, QMux deadlines, and draft-00 Pings

## Goal

After [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) made the
idle timer the only close, only a protected packet keeps an established kuic
connection alive, a QMux driver blocked on its transport still wakes for a
shortened deadline, a draft-00 WebSocket with only `ping_interval` set sends
Pings, and IETF route demotion costs nothing per wake when nothing changed.
Each fix has a regression test on the paused clock. No public API or wire
change.

## Plan

Found by the retroactive Codex review of PRs that landed while Codex was at its
usage limit (2026-12-01T18:30Z to 2026-12-02), each verified against main at
`a62650a98f`. The fixing PR lists each originating PR under `## Caused by` as
`- [moq-dev/moq#N](url) - what it got wrong (found by reviewer)`.

1. **An unprotected packet refreshes an established connection's idle timer.**
   `on_packet_authenticated` still calls `reset_idle_timeout` and sets
   `permit_idle_reset` for `packet == None` (`rs/kuic/src/connection/mod.rs:2697-2699`).
   A Version Negotiation packet carrying our CID is routed to an established
   connection (`rs/kuic/src/endpoint.rs:1339-1343`) and refreshes the timer
   before it is dropped (`mod.rs:3341-3344`), so an on-path sender can hold a
   dead session open. Fix: once Established, reset only for `packet.is_some()`.
   Test: spoofed VN packets don't delay the idle close.
   Caused by [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) (found by reviewer)
2. **A QMux driver blocked on its transport misses a shortened deadline.**
   While blocked or unflushed it registers no transmit waiter
   (`rs/qmux/src/driver.rs:319-333`) and sleeps on the old deadline
   (`driver.rs:395-399`), and `Connection::set_limits` only calls
   `wake_transmit` (`rs/kuic/src/connection/mux/mod.rs:557-561`), so a shorter
   `ping_interval` waits for the old deadline, or for the transport to drain
   when there was none. Fix: a waiter for deadline changes the driver registers
   every step, woken from `set_limits`.
   Caused by [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) (found by reviewer)
3. **A draft-00 WebSocket ignores `ping_interval` without an idle timeout.**
   `Ping::for_session` returns `None` when `idle_timeout` is unset
   (`rs/qmux/src/transport/websocket.rs:47-56`), and the interval is fixed when
   the transport is built, so `Session::set_limits` (`rs/qmux/src/session.rs:251-259`)
   never reaches it, contradicting `rs/qmux/src/config.rs:59-62`. Fix: schedule
   Pings whenever either value is set, with the close deadline optional, and
   carry `set_limits` changes to the transport.
   Caused by [moq-dev/moq#10130](https://github.com/moq-dev/moq/pull/10130) (found by reviewer)
4. **IETF route demotion rewrites every advert per wake.** Each
   `RunRoute::poll_requested` pass runs `drain_route` under the subscriber lock
   (`rs/moq-net/src/ietf/subscriber.rs:3306-3312`), rewriting `draining` on
   every advert (`subscriber.rs:3171-3180`), one per PUBLISH_NAMESPACE the peer
   holds for the path. Fix: keep one `draining` bit on the entry, applied when
   an advert is promoted in `attach` and on withdraw.
   Caused by [moq-dev/moq#9838](https://github.com/moq-dev/moq/pull/9838) (found by reviewer)

Public API: none. Wire: none.

## Related

- [What the binding defaults report as the idle timeout](/quest/m2/ffi-idle-timeout-defaults.md) - the same review's API-facing liveness finding
- [Consolidate QMux](/quest/m4/qmux-consolidation/core.md) - merges the timers item 2 touches
