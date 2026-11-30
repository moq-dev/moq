# [M] A JS relay's copy fills below its start every run

## Goal

`just test relay-fill` (`relay_fill::relay_fill_javascript`, lite-07) passes every run, so the scheduled
Interop `Relay fills` step is green. A reader that joins a JavaScript relay with `Range::ALL` after
another reader started the relay's copy at group 3 gets groups 0 to 4, fixed at the cause in
`js/net`, never by a retry or a longer wait.

This blocks the `0.22.0` cut (decided 2026-11-29, maintainer): the cut waits for it to land and for a
green scheduled Interop run after it, and does not cut with `Relay fills` red.

## Plan

Reproduced 2026-11-30 at `main` (`3be969a376` plus the harness fixes in the quest's PR): 7 of 12 runs of
`bash ../sh/local.sh cargo nextest run -p moq-tokio --test integration -E 'test(relay_fill_javascript)' --run-ignored all --no-capture`
from `test/` failed, with `moq-lite-07-wip below the start: got {3000: "group 3", 4000: "group 4"}`
after the reader's 10 s wait. The scheduled run of 2026-11-28
([46166329015](https://github.com/moq-dev/moq/actions/runs/46166329015)) failed the same way once, and
that run's night was dropped as a one-off, but the 2026-11-29 run never reached lite-07 (lite-05
failed first), so this is the first look at it since.

Traced with temporary logging in `js/net/src/lite/publisher.ts`'s serving loop and the Rust upstream's
debug log, for a failing and a passing run:

- Both runs: the upstream Rust publisher serves keys 2000, 1000, 0 after the JS copy widens its
  subscription (two `subscribe update`s from the reader), so the fill reaches the relay.
- In a failing run the JS serving loop pops `drop [0,3000) NotFound` (`not found: group 0`) **before**
  those groups arrive. The record then tells the whole span as dropped, so when groups 2000, 1000 and
  0 land they hit `record.told(key)` and are closed unserved. The reader sees only 3000 and 4000.
- In a passing run the same loop pops the groups first, and the finer NotFound drops (`[1,1000)`,
  `[1001,2000)`, `[2001,3000)`: the keys between them) come after.

So the copy names `[0, 3000)` NotFound while the widened upstream request is still in flight, which
the serving loop's `awaitsUpstream` guard exists to prevent. Start from where `track.ts`'s `#tryDrop`
folds `givenUp(drops, refused, ...)` and where the copy marks a below-start span refused. Write a
`js/net` test that holds the upstream's answer back until after the reader's update and expects the
groups, then fix it. Rust's `Cursor` is the reference for the same rule; check it for the mirror.

The other failure seen once in 30 runs of the same test is `narrow: got {4000}, wanted {3000, 4000}`:
the narrow join's 500 ms budget ages group 3 out when the relay takes longer than usual to start.
Decide whether the test's budget reads wall time (fix the test to count on an event) or the copy's
(a second bug) before changing anything.

Public API: none. Wire: none.
