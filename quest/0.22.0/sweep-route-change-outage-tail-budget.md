# [S] Fix route_change outage tail delivering group past 4 s budget

## Goal

Capture a failing random-schedule seed, diagnose, and fix `route_change::resume_delivers_the_outage_tail_within_the_budget` delivering group 5 past its 4 s budget, adding a deterministic fixed-seed regression without loosening assertions.

Non-goals: loosening the 4 s budget or `resumed(6..=12)` assertion, adding sleeps/retries, marking the test flaky, or modifying open PR `#14877`.

## Plan

Imported 2026-12-28 from [#14903](https://github.com/moq-dev/moq/issues/14903) (split into three `[S]` quests; [sweep-silent-hangup-group-reset-order.md](/quest/0.22.0/sweep-silent-hangup-group-reset-order.md) owns `## Closes`).

### Milestone placement (`0.22.0` rather than `0`)

Follows the 2026-12-28 `#14712` local-discovery precedent recorded in [rs-sweep-moq-net-failures.md](/quest/0.22.0/rs-sweep-moq-net-failures.md): keeps Weekly release `just rs sweep` green on `main` without blocking `quest/0/` emergency cuts or churning open PR `#14877`. Promote to `quest/0/` per [quest/README.md](/quest/README.md) if a release check or Weekly release alert fails on it.

### Context & verified locations

- Observed in `#14903`: `route_change::resume_delivers_the_outage_tail_within_the_budget` fails in 3 of 65 runs under `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random` on both `main` (`53a8cc7a6b`) and with `#14877` applied, delivering group 5 past its 4 s budget (expected group 4 frames `1..10` plus `resumed(6..=12)`).
- `#14903` left an unfilled `SEEDS` placeholder and noted `route_change` has not yet been investigated, so capturing a failing seed locally is the first step.
- Verified locations:
  - `rs/moq-net/tests/integration/route_change.rs:847-956`: `undetected_outage`, `resumed`, `resume_delivers_an_outage_within_the_budget`, and `resume_delivers_the_outage_tail_within_the_budget`. Topology: `P -> O -> M1 -> E` (active) with cold backup `O -> M2 -> E`; 1 s groups of 10 frames (`STEP = 100 ms`). `M1` goes silent at `(4, 0)`, `O` aborts `o_m1` after group 6, and `E` aborts `m1_e` 250 ms past group 9 to resume on `M2` under a 4 s budget while `p_o` holds and releases unis newest-first (`release_unis_by_priority()`). Group 5's successor (group 6) arrived more than 4 s earlier, so group 5 must be skipped as stale.
  - Route-resume budget and staleness enforcement paths:
    - `rs/moq-net/src/model/resume/reader.rs` (`Reader::resumed`, range/anchor placement on route switch)
    - `rs/moq-net/src/model/resume/copy.rs` (`Serving::stale`, `Copy::retains`)
    - `rs/moq-net/src/model/resume/recover.rs` (`stale_under`, `poll_old`)
    - `rs/moq-net/src/model/track/state/expiry.rs` (`stale`, `gives_up`, `mark_lapsed`, `mark_unfed_lapsed`)
    - `rs/moq-net/src/model/track/cursor.rs` (`Cursor::gives_up`) and `rs/moq-net/src/model/track/subscriber.rs` (`Taking::may_take`)

### Steps

1. **Capture failing seed(s) locally**: loop `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random just rs test -p moq-net --test integration -E 'test(=route_change::resume_delivers_the_outage_tail_within_the_budget)'` across seeds (3/65 ~ 4.6% hit rate; check `pct` as well) until group 5 is delivered past the 4 s budget, and record the exact reproducing seed(s).
2. **Diagnose why group 5 escaped the 4 s budget**: trace the captured seed across `P`, `O`, `M2`, and `E` when `E` resumes over `M2` and `O` re-requests from `P` with descending release. Inspect whether group 5 is served before successor arrival / live-edge timestamps settle on `O`, `M2`, or `E`, or whether a lapsed/unfed copy or `Reader::resumed` range placement bypasses `gives_up` / `Serving::stale`.
3. **Fix at the root cause**: enforce the 4 s staleness budget deterministically across task schedules during route resume without loosening test assertions or altering the 4 s budget. Mirror in `js/net` per `AGENTS.md` if shared resume/staleness semantics change.
4. **Add deterministic fixed-seed regression**: add a minimized fixed-seed regression pinning the captured seed(s) (plus schedule perturbations) so the race stays closed.

### Verification

- Replay the captured seed(s) with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=<seed> just rs test -p moq-net --test integration -E 'test(=route_change::resume_delivers_the_outage_tail_within_the_budget)'`.
- Run multi-seed `random` and `pct` loops of `route_change::resume_delivers_the_outage_tail_within_the_budget` and `just rs test -p moq-net --test integration -E 'test(route_change)'`.
- Run `just rs sweep`, `just js fast net` (if `js/net` changes), and `just ci`.

Public API: none. Wire: none.

## Related

- [#14903](https://github.com/moq-dev/moq/issues/14903) - parent issue (`sweep-silent-hangup-group-reset-order.md` owns `## Closes`)
- [Fix silent_hangup group reset vs track finish task-order race](/quest/0.22.0/sweep-silent-hangup-group-reset-order.md) - sibling failure split from `#14903`
- [Fix moq-lite-06 live join partial group before jump](/quest/0.22.0/sweep-lite06-live-join-partial-group.md) - sibling failure split from `#14903`
- [Fix moq-net rs sweep lost wakeups and history_after_live failures](/quest/0.22.0/rs-sweep-moq-net-failures.md) - sibling `rs sweep` epic (`#14712`, open PR `#14877`)
