# [M] Unify publisher waiting-group and challenger ranking to prevent give-way livelock

## Goal

`rs/moq-net`'s `moq-lite` publisher ranks a credit-waiting group and any challenger returned by `poll_recv_group_above` under one shared ranking rule and only gives way when the challenger strictly outranks the waiting group under that same rule, making the two-group ping-pong livelock impossible. Remove the overly broad `KNOWN` livelock entry in `rs/moq-relay/tests/integration/fault_schedules.rs` so future server-task livelocks fail CI instead of being masked.

Non-goals: public API changes, wire format changes, or JS changes (`js/net` has no credit-waiting give-way path).

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` of [moq-dev/moq#13131](https://github.com/moq-dev/moq/issues/13131)):
- ✅ First attempt to build a deterministic failing unit test exercising the waiting-group vs challenger ranking mismatch; unify both sides onto one ranking rule and require a strictly higher rank to give way/swap; land the ranking fix as hardening even if no deterministic repro is hit (a hit pins a relay core indefinitely); and remove the overly broad `KNOWN` entry matching any livelock in `rs/moq-tokio/src/server.rs` so future livelocks are never masked (rejected: keeping the broad `KNOWN` entry until seed 13 case 1416 reproduces again; leaving two independent rank calculations in publisher and cursor).

### Root cause on `origin/main`

Note: the original fault-schedule repro (`MOQ_FAULT_SEED=13 MOQ_FAULT_CASE=1416` on [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829)) no longer reproduces on `main`, and `rs/moq-relay/tests/integration/fault_schedules.rs:108-111` carries a broad `KNOWN` entry (`"livelock: the task spawned at rs/moq-tokio/src/server.rs"`) that masks every server-side task livelock.

The underlying structural mismatch remains on `origin/main`:
1. In `rs/moq-net/src/lite/publisher.rs`:
   - `TrackRun::stuck` (`:7141-7151`) asks `self.cursor.admit` (`rs/moq-net/src/transport/open/cursor.rs:42-48`) for `Admit::Above(waiting)` using `GroupServe::rank` (`:7889-7894`), which computes `(self.policy.priority, crate::priority::in_group(self.key, self.frame_start, self.policy.order))` from `TrackRun::covering` (`:7156-7170`) and `Steer::serving` / `poll_policy` (`:4339-4370`).
   - `TrackRun::poll_track` (`:5968, 6049-6050`) passes that `Admit::Above(waiting)` rank to `poll_recv_next` (`:3726`) -> `track::Subscriber::poll_recv_group_above` (`rs/moq-net/src/model/track/subscriber.rs:403-411`).
   - When `poll_recv_group_above` returns a challenger, `TrackRun::serve` (`:7122-7130`) calls `self.give_way()` (`:7179-7193`), returning the waiting group to the cache unread and installing the challenger as `self.opening`.
2. In `rs/moq-net/src/model/track/cursor.rs` and `rs/moq-net/src/model/resume/reader.rs`:
   - `Cursor::best_unread` (`cursor.rs:2186-2258`, specifically `:2224`) computes a candidate's rank independently as `(policy.priority, crate::priority::in_group(key, 0, policy.order))` from that copy's `self.filter.window.ranked()` and `state.is_stale(..., drift.edge, ...)`.
   - `Resume::poll_first` (`reader.rs:1441-1585`, specifically `:1569-1583`) picks across route copies (`rank >= other`) where each copy ranks by its own window/policy state.
   - `Subscriber::poll_recv_group_above` (`subscriber.rs:408-409`) compares `reserved.rank() > above` (the cursor/copy rank against `GroupServe::rank`), NOT two ranks computed by the same rule.
3. Because the two sides compute rank from different inputs (`GroupServe` uses `TrackRun::covering`, `self.frame_start`, and `poll_policy` aging, while `best_unread` / `Resume::poll_first` use per-copy `filter.window` with `frame_start = 0` and `drift.edge` staleness), group A can have `GroupServe::rank(A) < cursor_rank(B)` while group B simultaneously has `GroupServe::rank(B) < cursor_rank(A)`. Each poll then swaps A and B via `give_way`, spinning the session task forever without advancing time.

### Approach

- **Attempt a deterministic repro first**:
  - Inspect all inputs where `GroupServe::rank` (`TrackRun::covering` + `frame_start` + `poll_policy`) and `Cursor::best_unread` / `Resume::poll_first` (multi-range policies, unplaced/newly placed ranges, frame-offset starts, aged budgets, or resumed route copies with differing windows/floors) can disagree on two unread groups while stream credit is exhausted.
  - Write a targeted failing unit test under `rs/moq-net` (e.g. `rs/moq-net/src/lite/publisher/serve_group_test.rs` or `rs/moq-net/src/model/resume/test.rs`) that triggers the rank disagreement and swap loop when possible; if the exact multi-copy/multi-range trigger from seed 13 case 1416 is no longer reachable via the public/internal path, still add deterministic unit tests locking in the unified ranking invariant directly.
- **Unify waiting-group and challenger ranking onto one rule**:
  - Eliminate the duplicate rank computation between `GroupServe::rank` and `Cursor::best_unread` / `Resume::poll_first` so both the waiting group and every candidate compared in `poll_recv_group_above` (including across resumed route copies) are ranked by one authoritative function/source (for example, returning the rank chosen by the read alongside the reserved group and keeping or recomputing the waiting group's rank from the exact same rule, including matching `frame_start` / policy / window semantics).
  - Verify `Resume::poll_first` (`rs/moq-net/src/model/resume/reader.rs:1569-1583`) evaluates candidate copies consistently with the subscription's unified ranking rule rather than mixing incompatible per-copy window ranks.
  - Ensure `give_way` / swap requires a strictly higher rank (`challenger > waiting`) under that single total order, and add a `debug_assert!` (and/or guarded check) ensuring a waiting group never gives way to one it outranks or ties under the unified rule.
- **Remove the broad `KNOWN` entry**:
  - Delete the `"livelock: the task spawned at rs/moq-tokio/src/server.rs"` entry for `#13131` from `KNOWN` in `rs/moq-relay/tests/integration/fault_schedules.rs:108-111` (keep only the remaining unrelated `#13406` entry).

### Verification

- **Unit tests (`rs/moq-net`)**:
  - Regression test for the ranking-mismatch repro (if triggered) proving the publisher never ping-pongs two groups on `give_way` and parks cleanly while waiting for stream credit.
  - Unit tests covering multi-range mixed-policy subscriptions, frame-offset group starts, aged budgets, and resumed multi-copy tracks under credit exhaustion, asserting that a waiting group only gives way to a strictly higher-ranked challenger under the single ranking rule and never swaps back with the group it displaced.
  - Existing scheduling tests in `rs/moq-net/src/lite/publisher/serve_group_test.rs`, `rs/moq-net/src/model/track/test/ranked.rs`, and `rs/moq-net/src/model/resume/test.rs` pass.
- **Fault schedules (`rs/moq-relay`)**:
  - Run `just test fault-schedules` (at least the merge-gate cases plus a short sweep) with the `#13131` `KNOWN` entry removed.
- Run `just check`.

Public API: none. Wire: none.

## Closes

- [#13131](https://github.com/moq-dev/moq/issues/13131)
