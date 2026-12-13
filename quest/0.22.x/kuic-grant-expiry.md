# [M] Expire kuic admission grants by liveness, not credit-event count

## Goal

A kuic writer woken with a grant of connection credit keeps it until it polls, even when the driver
handles several ACKs or `MAX_DATA` frames before the writer's task runs, and a grant whose writer gave
up never strands credit, even on a connection with nothing in flight to produce another credit event.

Found by [moq-dev/moq#11411](https://github.com/moq-dev/moq/pull/11411): an unpolled grant lapses
after two credit events (an ACK frame, a `MAX_DATA`, a send window change, or a qmux record). A batched
driver can revoke a live writer's grant, and a `MAX_DATA`-exhausted connection with nothing in flight
never revokes a dead writer's.

## Plan

Decided 2026-12-13 (via `/quest-run`, acting on the maintainer's standing permission while away after `quest advise`): ✅ expire grants by a deadline from `now` bounding local executor scheduling latency with a connection-timer check where credit settles, keeping all public `kuic` signatures intact under `phase = "additive"` (rejected: per-driver-turn expiry, which stays framing-coupled and leaves idle stalls open; keeping the 2-credit-event count).

1. **Broaden measurement first**: Count how often a grant lapses before its writer polls under `moq-tokio` (`IO_LOOP_BOUND = 160`), `moq-uring` (GRO batches in `endpoint::Inner::demux`), and `qmux` (inbound 64 KiB batch + per-record `transmitted()` flush loop), covering both `MAX_DATA` and `send_window` saturation (noting `received_ack_of` sets `credit_freed = true` and ages grants even when `MAX_DATA` is the bottleneck). Use the measurement to choose the concrete local-scheduling TTL constant.
2. **Sans-IO grant dating under `phase = "additive"`**: Keep all public `kuic` signatures intact (`mux::Connection::transmitted`, `set_limits`, `send::Stream::{poll_write, finish, reset, reset_at, set_group}`, `send::Groups::set_priority`). Represent grant expiry as `Option<Instant>` (matching `SendStalls::Episode::Blocked` -> `Since(now)`): stamp `now + ttl` when issued with `now`, or leave undated when issued without `now` and stamp on the next `observe_credit(now)` (never from a cached stale `last_now`). Preserve the original deadline on `grant_top` top-ups.
3. **Share the deadline hook across QUIC and QMux without growing `Connection`**: Expose `StreamsState::grant_deadline(&self) -> Option<Instant>` alongside `receive_rate_deadline()` and wire it into both `kuic::connection::Connection::{poll_timeout, handle_timeout}` and `kuic::connection::mux::Connection::{poll_timeout, handle_timeout}`, avoiding a new `TimerTable` slot (respecting `rs/kuic/tests/layout.rs`'s 7664-byte bound).
4. **Avoid timer-wheel churn without deadlocking late writers**: Return a grant deadline from `grant_deadline()` only when at least one writer is waiting behind held grants (`!admission.is_empty()` / `admission.any_blocked()`), so single-writer saturated connections do not reset the timer wheel twice per credit batch. To prevent a later writer from deadlocking behind a dead sole grant, wake the driver in `write_now` whenever a writer blocks while `admission.granted() > 0`, and wake the driver whenever a `now`-less handle call creates a grant while waiters remain.
5. **Fix timer re-arming in all three drivers**:
   - `qmux`: refresh `state.conn.poll_timeout()` *after* the `transmitted()` flush loop in `rs/qmux/src/driver.rs`, and wake `state.deadline_changed` when handle calls need a grant timer while `!self.room` (when `poll_transmit` is skipped).
   - `moq-tokio` and `moq-uring`: ensure driver wakes reach `poll_timeout()` / `observe_credit(now)` for undated handle-created grants and late-blocked writers (including backpressured transmit paths where `poll_transmit` is skipped).
6. **Tests**: Extend `rs/kuic/src/connection/streams/admission/test.rs` (including `grants_never_strand_credit` proptest) with time-advance operations covering batched credit events, late-arriving waiters behind dead grants, and idle `MAX_DATA`-exhausted reclamation.

Public API: none. Wire: none.
