# [M] Lite-05/06 budgets and served-copy skips after the re-review

## Goal

A lite-05/06 publisher still serves a cached group a later budget widening
re-offers, a JS relay forwards a serving copy's below-floor skips as Rust does,
and naming owed drops or harvesting skips after a route switch costs work
linear in what changed, not readers times runs. Each fix has a regression test
(mirrored in Rust and JS where both sides have the path), and the skip harvest
gets a failover benchmark swept over reader count and cached run count. No
public API or wire change.

## Plan

Found by the retroactive Codex review of PRs that landed while Codex was at its
usage limit (2026-12-01T18:30Z to 2026-12-02), each verified against main at
`a62650a98f`. The fixing PR lists each originating PR under `## Caused by` as
`- [moq-dev/moq#N](url) - what it got wrong (found by reviewer)`.

1. **A narrowed budget names cached history final, so a later widening can't
   serve it.** When the budget narrows (100 to 50 ms), `name_history` sets
   `placed = from` and tells everything untold in `vouched..from` as
   `Report::Final` stale (`rs/moq-net/src/lite/publisher.rs:6314-6350`). A later
   widening re-offers cached groups there, but the serve path skips any key
   already told (`publisher.rs:6943-6949`), so they never reach the wire, which
   contradicts `name_skipped`'s doc ("a wider budget may still serve a stale
   one"). JS matches (`js/net/src/lite/publisher.ts:2462-2488`). lite-06 is the
   default clients negotiate. Fix: name as final only what the publisher's own
   upstream verdict or the track's Max Age bound proves no later widening can
   offer (a group this relay merely evicted can still be refetched upstream,
   so its absence from the cache is no proof), and leave the rest below the
   start untold, keeping #10037's
   coalescing for what does get named. Test: narrow, then widen twice, and
   every cached group in the widened span arrives.
   Caused by [moq-dev/moq#10037](https://github.com/moq-dev/moq/pull/10037) (found by reviewer)
2. **JS never forwards a serving copy's below-floor skips.** #10095 added Rust
   `Reader::keep_floor_skips` (`rs/moq-net/src/model/resume.rs:3161`) with
   regression tests but no JS: `trySkip` reads only `route.skips`
   (`js/net/src/resume.ts:2458-2494`) and the serving copy's drop poll is
   clipped to its cursor start (`js/net/src/track.ts:6968-7010`), so after a
   switch a reader owed those keys waits until the copy is let go. Fix: port
   `keep_floor_skips` and `Consumer::skips_since` to JS `Resume` with the three
   regression tests.
   Caused by [moq-dev/moq#10095](https://github.com/moq-dev/moq/pull/10095) (found by reviewer)
3. **Naming owed drops rebuilds the skip set per gap.** Each `name_owed` step
   (`publisher.rs:6396-6433`) calls `next_settled_drop`, which runs `let_go`
   (`resume.rs:4116-4129`); while a capped replaced copy drains, `let_go`
   rebuilds `skipped_in(groups.0..end)` (`resume.rs:3022-3029`), walking every
   drop run in the span, so a switch costs gaps times runs. Fix: compute it
   once per generation and window, or skip the retention pass when no replaced
   copy changed.
   Caused by [moq-dev/moq#10037](https://github.com/moq-dev/moq/pull/10037) (found by reviewer)
4. **Each reader re-harvests the whole skip index after a switch.** Every
   reader's `keep_floor_skips` resets `SkipsSeen` on a generation change, so
   its first call walks all of `drops_changes` from 0
   (`rs/moq-net/src/ledger.rs:102-109`) under the copy's lock and re-learns the
   same runs into the shared `Skips`. Fix: harvest below-floor skips once per
   generation on the front, not per reader, and add the failover benchmark the
   Goal names.
   Caused by [moq-dev/moq#10095](https://github.com/moq-dev/moq/pull/10095) (found by reviewer)

Public API: none. Wire: none.

## Related

- [Settle skips, aborts, drops, and refusals the way the other side does](/quest/m3/skip-abort-rereview-fixes.md) - the same review's other `moq-net` findings
- [moq-dev/moq#10177](https://github.com/moq-dev/moq/pull/10177) - open lite-06 sparse-skip work in the same publisher paths
