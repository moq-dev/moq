# [S] Fix moq-lite-06 live join partial group before jump

## Goal

Fix `live_join::older_wire` (`moq-lite-06`, `KIO_SIM_SEED=1`) so a viewer joining just after a group ended under a 500 ms budget does not emit partial frames (`180..229`) and jump to the newer group (`240`) when the older group's header arrives first, without altering the published `moq-lite-06` wire format.

Non-goals: breaking or changing the published `moq-lite-06` wire format (`AGENTS.md`), loosening `plays_whole_groups` assertions, marking the test flaky, or modifying open PR `#14877`.

## Plan

Imported 2026-12-28 from [#14903](https://github.com/moq-dev/moq/issues/14903) (split into three `[S]` quests; [sweep-silent-hangup-group-reset-order.md](/quest/0.22.0/sweep-silent-hangup-group-reset-order.md) owns `## Closes`).

### Milestone placement (`0.22.0` rather than `0`)

Follows the 2026-12-28 `#14712` local-discovery precedent recorded in [rs-sweep-moq-net-failures.md](/quest/0.22.0/rs-sweep-moq-net-failures.md): keeps Weekly release `just rs sweep` green on `main` without blocking `quest/0/` emergency cuts or churning open PR `#14877`. Promote to `quest/0/` per [quest/README.md](/quest/README.md) if a release check or Weekly release alert fails on it.

### Context & verified locations

- Observed in `#14903`: `live_join::older_wire` fails 5 of 60 random seeds and reproduces deterministically on seed `1`:
  ```sh
  KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=1 just rs test -p moq-net-tests --test integration -E 'test(=live_join::older_wire)'
  ```
- At `t = 8.27 s`, the viewer subscribes over `moq-lite-06` under a 500 ms budget (`SHORT`) on a link needing ~333 ms to carry a 2 s group (60 frames at 30 fps) to a group that ended at `8.0 s`. When the older group's header arrives before the newer group's header, `fmp4::Export` has already emitted frames `180..229` by the time the 500 ms budget expires, so it jumps to `240`. When the newer group arrives first, the viewer starts cleanly at `240` with zero jumps.
- Prior related fixes: `#13477` (`984f7285ec`, fixed `moq-lite-07` live-join whole-group startup in `rs/moq-mux/src/container/consumer.rs`) and `#10635` (`3f2619e522`, fixed `moq-lite-06` joins on `moq-lite-07` copies starting where their budget reads in `rs/moq-net/src/lite/publisher.rs`).
- **Wire constraint (`AGENTS.md`)**: `moq-lite-06` is a published wire version and must never break or change on the wire (for example, `SubscribeResponse::Start` is not valid on `moq-lite-06`). Keep the fix strictly local to `moq-lite-06` sender/publisher, subscriber/consumer, or `moq-mux` container/export handling.
- Verified locations:
  - `rs/moq-net-tests/tests/integration/live_join.rs:220-235, 294-309`: `plays_whole_groups`, `SHORT = 500 ms`, and `older_wire`.
  - `rs/moq-mux/src/container/consumer.rs:1325-1385`: `poll_first` and `poll_whole_start` (waits for a superseded first group to arrive whole only when `successor || self.largest.is_some_and(|largest| largest.group > group)`, which `moq-lite-07` learns up front from `SUBSCRIBE_START` / `largest`, whereas `moq-lite-06` can deliver the older group's header before the newer group or any `largest` update).
  - `rs/moq-net/src/lite/publisher/subscribe.rs:99`, `rs/moq-net/src/lite/publisher/run.rs` (`Bounds::legacy`, `moq-lite-06` live-join group selection and send order).
  - `rs/moq-net/src/lite/subscriber/` and `rs/moq-mux/src/container/fmp4/export.rs:1155-1160`.

### Steps

1. **Reproduce with `KIO_SIM_SEED=1`**: run the exact repro command above and trace the relay-to-viewer `moq-lite-06` stream sequence (which groups the relay selects and sends at `8.27 s`, when each header arrives, and why `Consumer::poll_whole_start` / `fmp4::Export` begins emitting `180..229`).
2. **Fix locally without wire changes**: apply the root-cause fix strictly within local `moq-lite-06` publisher/subscriber or `moq-mux` consumer/export handling so an already-ended/expiring older group on a live join never emits partial frames and jumps to the newer group when its header arrives first (and still delivers whole groups cleanly when it fits the budget or when the newer group arrives first). Mirror in `js/net` or `js/hang` per `AGENTS.md` if shared logic changes.
3. **Add deterministic regressions for both arrival orders**: add fixed-seed regression coverage (including `KIO_SIM_SEED=1` and explicit older-group-first vs newer-group-first arrival orders) without loosening assertions or marking flaky.

### Verification

- `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=1 just rs test -p moq-net-tests --test integration -E 'test(=live_join::older_wire)'`
- Multi-seed `random` and `pct` runs of `live_join::older_wire` plus `just rs test -p moq-net-tests --test integration -E 'test(live_join)'`
- `just rs sweep`
- `just test interop --all` (if `moq-net` wire/publisher handling changes) and `just js fast net` / `just js fast hang` (if mirrored)
- `just ci`

Public API: none. Wire: none.

## Related

- [#14903](https://github.com/moq-dev/moq/issues/14903) - parent issue (`sweep-silent-hangup-group-reset-order.md` owns `## Closes`)
- [Fix silent_hangup group reset vs track finish task-order race](/quest/0.22.0/sweep-silent-hangup-group-reset-order.md) - sibling failure split from `#14903`
- [Fix route_change outage tail delivering group past 4 s budget](/quest/0.22.0/sweep-route-change-outage-tail-budget.md) - sibling failure split from `#14903`
- [Fix moq-net rs sweep lost wakeups and history_after_live failures](/quest/0.22.0/rs-sweep-moq-net-failures.md) - sibling `rs sweep` epic (`#14712`, open PR `#14877`)
