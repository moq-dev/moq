# [S] Fix silent_hangup group reset vs track finish task-order race

## Goal

Fix the random-schedule task-order race in `silent_hangup::a_lagging_reader_ends_with_everything_that_landed` so a lagging reader (`paused: true, late: None, whole: false`) deterministically observes the landed frames, the cut-short last group, and clean track end (`["5", "6", "cut"], ["end"]`) across both single-session and reconnect runs.

Non-goals: loosening test assertions, marking the test flaky, skipping `KIO_SIM_PROBE=1`, or modifying open PR `#14877`.

## Plan

Imported 2026-12-28 from [#14903](https://github.com/moq-dev/moq/issues/14903) (sole `## Closes` owner across the 3-way split).

Decided 2026-12-28 (maintainer, `/quest-import` of [#14903](https://github.com/moq-dev/moq/issues/14903)): ✅ for `paused: true, late: None, whole: false`, the required contract is **deliver what landed (`["5", "6", "cut"], ["end"]`)**: a cleanly finished track (`audio.finish()`) ends cleanly after reporting the cut-short last group regardless of task order or reconnect (rejected: failing the reader with deterministic `["error"]`; keeping all three `#14903` failures in one `[M]` quest; folding into `#14877`).

### Milestone placement (`0.22.0` rather than `0`)

Follows the 2026-12-28 `#14712` local-discovery precedent recorded in [rs-sweep-moq-net-failures.md](/quest/0.22.0/rs-sweep-moq-net-failures.md): keeps Weekly release `just rs sweep` green on `main` without blocking `quest/0/` emergency release cuts or churning open PR `#14877`. Promote to `quest/0/` per [quest/README.md](/quest/README.md) if a release check or Weekly release alert fails on it.

### Context & verified locations

- `#14903` reported ~40% failure rate for `silent_hangup::a_lagging_reader_ends_with_everything_that_landed` under `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random` on both `main` (`53a8cc7a6b`) and with `#14877` applied. Only `paused: true, late: None, whole: false` cases fail, and either side of the comparison (`case.run(false)` over one session or `case.run(true)` across a reconnect) can receive `"error"` instead of `"end"`, proving a task-order race even over a single session.
- `#14903` left an unfilled `SEEDS` placeholder, so capturing a reproducing seed locally is the first step.
- `rs/moq-net/tests/integration/silent_hangup.rs:51-71`: `read` loop mapping `group.read_frame()` `Err(_)` to `"cut"` and `sub.recv_group()` `Ok(None)` / `Err(_)` to `"end"` / `"error"`.
- `rs/moq-net/tests/integration/silent_hangup.rs:355-417`: `HangUp::run` (`drop(group); drop(audio.finish().unwrap());` followed by `call.route.broadcast().close()` while the reader sleeps `BEHIND = 5 s`), `hang_up_as_over_one_session`, and `a_lagging_reader_ends_with_everything_that_landed`.
- `rs/moq-net/src/model/track/subscriber.rs`, `rs/moq-net/src/model/track/cursor.rs`, `rs/moq-net/src/model/track/state/lifecycle.rs`, `rs/moq-net/src/model/resume/`, and `rs/moq-net/src/lite/subscriber/`: track completion vs group reset and broadcast close ordering for a lagging reader.

### Steps

1. **Capture failing seed(s) locally**: run `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random` loops on `silent_hangup::a_lagging_reader_ends_with_everything_that_landed` (~40% hit rate; check `pct` as well) until a failing seed reproduces, and record the exact seed and `HangUp` parameters.
2. **Diagnose the task-order race**: trace why `sub.recv_group()` returns `Err(_)` (`"error"`) instead of `Ok(None)` (`"end"`) after the cut-short last group (`"cut"`) even though the publisher called `audio.finish()` cleanly before `route.broadcast().close()`. Check the race between track finish delivery, group reset propagation, and broadcast close / copy teardown in `rs/moq-net/src/model/track/` and `rs/moq-net/src/model/resume/` (and `rs/moq-net/src/lite/subscriber/`).
3. **Fix at the root cause**: ensure a cleanly finished track always completes its lagging reader with `Ok(None)` (`"end"`) after delivering every landed group (with the unfinished last group reporting `Err(_)` / `"cut"`), regardless of task scheduling order, broadcast close timing, or silent-session reconnect. Mirror in `js/net` per `AGENTS.md` if shared track/reconnect model semantics change.
4. **Enforce contract & add fixed-seed regression**:
   - In `hang_up_as_over_one_session` (`rs/moq-net/tests/integration/silent_hangup.rs:384-406`), assert the settled contract (`want.last() == Some("end")` and matching `"cut"` then `"end"` for `whole: false` too, not only `if whole`).
   - Add a minimized deterministic regression pinning the captured seed(s) and schedule perturbations without loosening assertions or marking flaky.

### Verification

- Replay the captured seed(s) with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=<seed> just rs test -p moq-net --test integration -E 'test(=silent_hangup::a_lagging_reader_ends_with_everything_that_landed)'`.
- Run multi-seed `random` and `pct` sweeps of `silent_hangup` and `just rs sweep`.
- Run `just js fast net` (if `js/net` changes) and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14903](https://github.com/moq-dev/moq/issues/14903)

## Related

- [Fix moq-net rs sweep lost wakeups and history_after_live failures](/quest/0.22.0/rs-sweep-moq-net-failures.md) - sibling `rs sweep` epic (`#14712`, open PR `#14877`)
- [Fix moq-lite-06 live join partial group before jump](/quest/0.22.0/sweep-lite06-live-join-partial-group.md) - sibling failure split from `#14903`
- [Fix route_change outage tail delivering group past 4 s budget](/quest/0.22.0/sweep-route-change-outage-tail-budget.md) - sibling failure split from `#14903`
