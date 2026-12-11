# [M] Judge history lookups, OLD runs, and join answers under the right budget (Rust and JS)

## Goal

A `moq-net` reader, in Rust and in `@moq/net`, judges a group as stale only
under a budget that can still place it: a pending history lookup is not
expired by an overlapping live range, a stale OLD run's settled suffix is
reported, and a wider join's answer is not overwritten by a narrower one. Each
bug has a mirrored Rust/JS regression test. No public API or wire change.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive reviews of PRs merged under quest `v0.27.0` to
`v0.29.0` ([moq-dev/moq#9917](https://github.com/moq-dev/moq/pull/9917)), each verified
against main at `c77db46fb6`. The fixing PR lists every originating PR below
under `## Caused by` as `- [moq-dev/moq#N](url) - what it got wrong (found by
reviewer)`, and adds one regression test per bug, mirrored in Rust and JS.

1. **An overlapping live range expires a pending history lookup.** A span
   still waiting on its history lookup is neither pending nor reaching, so it
   adds no budget layer (`js/net/src/window.ts:1750`, `:842`), and
   `Budget.at(time)` returns the overlapping live range's short max; `#staleAt`
   (`js/net/src/track.ts:7116`) and Rust (`rs/moq-net/src/model/track.rs:12243`)
   then let the ordered cursor pass a group the lookup will still return. Fix:
   count ranges waiting on a history lookup in `Window.budget` (Rust
   `Window::budget`) like unplaced ranges from their floor to their end,
   capped by the track's Max Age.
   Caused by [moq-dev/moq#9639](https://github.com/moq-dev/moq/pull/9639) (found by reviewer)
2. **Rust skips a history group on the poll that resolves its lookup.**
   `poll_peek_next` in `rs/moq-net/src/model/track.rs` snapshots
   drift before `probe` places the history span with an unlimited budget
   (`Window::found` in `rs/moq-net/src/model/subscription/window.rs`), so
   `poll_stale` judges the newly placed group under the expired live budget
   and commits the skip. Fix: take
   the filter revision before `probe` and recompute drift when it changed.
   Caused by [moq-dev/moq#9639](https://github.com/moq-dev/moq/pull/9639) (found by reviewer)
3. **Drop cursors miss the settled suffix of a stale run.** The drop cursor
   calls `settles` on a run clipped only to the scan span
   (`rs/moq-net/src/model/track.rs:11012-11015`), and `settles` needs every key
   from `start + 1` to the cap inside the reader's ranges (`track.rs:9663-9675`),
   so an OLD run starting in a hole of the reader's ranges is rejected whole
   even though its part inside a later range settles; the relay can then
   report those groups as final `NOT_FOUND`. JS has the same flaw at
   `js/net/src/track.ts:6525-6528`. Fix: split each drop run by the reader's
   ranges first and judge each piece from its own start, in both languages.
   Caused by [moq-dev/moq#9607](https://github.com/moq-dev/moq/pull/9607) (found by reviewer)
4. **A narrower START erases the wider probe's answer.** Join answers are kept
   one per `(lag, end)` and overwritten by the last range answered
   (`js/net/src/track.ts:1882`, `rs/moq-net/src/model/track.rs:6246-6260`),
   while probe selection reads per-range ticks and budgets
   (`js/net/src/lite/subscriber.ts:4220-4229`, Rust
   `rs/moq-net/src/lite/subscriber.rs:12771`). A 0 ms answer processed after
   the widened 100 ms probe's answer in one burst fails the wider reader's
   budget check (`track.ts:4406`) while the probe still counts as answered, so
   the wider reader waits with no fresh probe. Fix: key retained join answers
   by live Range ID (or keep the widest answer per join with its tick) and
   have placement pick answers the way `joinProbes` / `join_probes` judge them;
   test both STARTs in one burst.
   Caused by [moq-dev/moq#9735](https://github.com/moq-dev/moq/pull/9735) (found by reviewer)

Public API: none. Wire: none.

## Related

- [Ordered-read losses and stalls](/quest/0.22.0/ordered-read-rereview-fixes.md) - the sibling quest for the same cursor's hand-out bugs
