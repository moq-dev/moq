# [M] Fix withdrawn broadcast reporting Offline instead of End during relay handoff

## Goal

Trace what emits `Update(available: false)` during a slow peer handoff in `handoff::a_broadcast_withdrawn_while_its_peer_is_slow_to_move_ends` and ensure an explicit publisher withdrawal delivers `RouteKind::End` rather than being masked as `RouteKind::Offline`, with deterministic regression coverage.

## Plan

`moq-relay::integration` test `handoff::a_broadcast_withdrawn_while_its_peer_is_slow_to_move_ends` (`rs/moq-relay/tests/integration/handoff.rs:531-533`) intermittently hangs until nextest kills it at 120 s (reproduced 3/24 on `f9a7ecd393` and 2/24 on `6d5ce4c513` on aarch64 Linux). At `rs/moq-relay/tests/integration/handoff.rs:692-699`, the test calls `inward.route.withdraw()` and waits for `RouteKind::End`:

- Passing runs observe: `Start inward`, `Start outward`, `End inward`.
- Hanging runs observe: `Start inward (available: true)`, `Update inward (available: false)`, `Start outward`, `Offline inward`.

`RouteKind` (`rs/moq-net/src/model/origin/producer.rs:25-32`) documents `End` as the publisher-withdrawal event and `Offline` as the origin letting go of a route when a session closes or all paths are lost ("only an `End` says it stopped").

Steps:

1. **Trace the root cause deterministically** (never by loading host CPU): instrument or drive the handoff route-event flow across the peer, the draining old relay, and the staying subscriber (`rs/moq-relay/tests/integration/handoff.rs:665-705`) to find exactly what emits `Update inward (available: false)` and subsequently turns the withdrawal into `Offline inward`.
2. **Fix the route-event state machine**:
   - If the old draining relay / `moq-net` route layer masks an explicit withdrawal behind a transient `available: false` update or handoff retraction state while the peer session is still alive, fix `moq-net` / `moq-relay` so an explicit withdrawal wins and delivers `RouteKind::End`.
   - **Escalation catch**: if tracing proves the old draining relay's peer link legitimately closed before the withdrawal reached it (so the old relay genuinely lost the link and can only know `Offline`), stop and escalate as a consequential contract decision before relaxing `RouteKind::End`'s contract or accepting `Offline` in the test. Never paper over the hang by loosening the test assertion without settling the contract.
3. **Deterministic regression coverage**: add deterministic unit/sim or controlled-handoff tests covering withdraw-before-move, withdraw-during-move, slow-peer withdrawal, and normal handoff, and verify `handoff::a_broadcast_withdrawn_while_its_peer_is_slow_to_move_ends` passes reliably (`just rs fast moq-relay handoff`).

Public API: none. Wire: none.

## Closes

- [#14612](https://github.com/moq-dev/moq/issues/14612)
