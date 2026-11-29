# [M] Retain identity-scoped skips on the logical track across route switches

## Goal

A front / logical track (`resume::Producer` in `rs/moq-net/src/model/resume.rs` and `Route` in `js/net/src/resume.ts`) preserves every `Hole::Skip` declared by any route copy of the track's identity in one bounded, cache-billed record on the logical track itself, so route switches (including zero-boundary switches, draining copies, nested fronts, and new readers joining after a splice) never turn declared skips into `NOT_FOUND`.

Non-goals: migrating route-scoped drops (`Hole::Drop`, stale/abort verdicts), which belong to individual routes; full `resume::Reader` consolidation (tracked in [resume-track-consolidation](/quest/m3/resume-track-consolidation.md)).

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes):

- ✅ Move identity-scoped skip proof onto the logical track (billed to the cache pool and bounded with cache eviction), mirrored in Rust and JS, in `m2` gating [lite07-wire-invariants](/quest/m2/lite07-wire-invariants.md) and [lite07-finalize](/quest/m2/lite07-finalize.md) (rejected: unbounded per-reader `carried` skips on `resume::Reader`; deferring to `m3`).
- ✅ Supersedes and closes [moq-dev/moq#9764](https://github.com/moq-dev/moq/pull/9764) (`fix/splice-keeps-skips`), adopting the logical-track redesign recorded in its Decisions and fixing all CodeRabbit/review findings.

Why:
- Every route copy of a front shares the same verified track identity, so `Hole::Skip` ("never produced") is an immutable content fact of the logical track.
- Today `Front` / `resume::Producer` keeps only `Info` on the logical track. `is_skipped`, `hole_end`, and `next_in_range` query only `copies.last()`; zero-boundary switches (`boundary() == None`) immediately `copies.clear()`; `let_go` drops old copies' skips; and new readers joining after a splice see none. Once the track finishes, the relay's `TrackRun::drop_unserved` names those skipped keys `NOT_FOUND`.
- Storing `carried` skips per `resume::Reader` (as in `#9764`'s head) grows unboundedly when a reader never polls drops, misses zero-boundary switches, breaks when `Delivered::reopen` lowers the floor, and disagrees across nested fronts (`hole_end` vs `skipped_in`).

Scope and implementation guidance (`rs/moq-net/src/model/resume.rs`, `rs/moq-net/src/lite/publisher.rs`, `js/net/src/resume.ts`):

1. **Logical-track skip record (Rust and JS):**
   - Keep one shared skip record on `resume::Producer` / `Route` (billed to the track's cache pool and bounded/reclaimed under pool pressure so peer-supplied sparse skips cannot grow memory unboundedly), and mirror it on JS `Route` (`js/net/src/resume.ts`).
   - Treat any skip run evicted under pool pressure as **unknown** (never claiming it absent from the publisher): if a late or widened reader reaches an evicted span after the old route retired, query upstream for its verdict rather than letting `TrackRun::drop_unserved` synthesize `NOT_FOUND` for a group the publisher would answer with `SKIP`.
   - Seed every newly spliced copy with the logical track's known skips on `splice` / `serve_from`, and harvest skips from replaced/draining copies (including beyond a replaced copy's replacement cap and on zero-boundary switches where `boundary() == None`).
   - Consult the logical track's skips consistently across all cache queries (`hole_end`, `is_skipped`, `next_in_range`, `skipped_below`, `skipped_in`), including nested fronts reading another front's track, and wake drop polls when newly learned skips become reportable (including when a waiting time start resolves or ranges widen).
2. **Publisher finish drain order (`rs/moq-net/src/lite/publisher.rs`):**
   - In `TrackRun`'s `Recv::Finished` arm, drain queued skip verdicts via `poll_forward_drop` before the `awaits_upstream` gate (so already-answered ranges are not withheld behind unrelated upstream waits) and before `drop_unserved` names any unserved runs `NOT_FOUND`.

Validation:
- Unit tests in Rust and JS covering: skips carried across a switch (with boundary and with zero boundary), skips beyond the replaced copy's cap, new readers joining after a splice, skips becoming reportable after range widening or time-start resolution, nested fronts (`is_skipped` / `hole_end` / `skipped_in` agreement), bounded memory under sparse peer skips, and querying upstream (rather than synthesizing `NOT_FOUND`) after pool pressure evicts a skip entry.
- Run `/verify-resume`, `just check`, and `just test interop --all`.

Public API: none. Wire: none (`lite-07` already specifies that relays forward and cache `SUBSCRIBE_DROP(SKIP)`).

## Related

- [Consolidate moq-net track and resume state machines](/quest/m3/resume-track-consolidation.md) - broader `resume::Reader` consolidation after `0.22.0`
- [Fix moq-net resume reader audit bugs (lock-held retry, unjudged time start, held recovery, expired copy)](/quest/m3/resume-reader-audit-fixes.md) - other non-breaking `resume` fixes
- [Enforce proven lite-07 accounting, unified non-07 wait timer, and sound idle and live-join completion](/quest/m2/moq-net-proven-tail-and-idle.md) - sibling `moq-net` root-cause quest
