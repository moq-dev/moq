# [S] Prove moq-json snapshot and sliding-window rollover invariants with kla

## Goal

Exhaustively check `moq-json`'s snapshot and sliding-window group rollover, gap skipping, and resynchronization state machines (`rs/moq-json/src/{window,snapshot}/{decoder,encoder,consumer}.rs`) with `kla` in `cargo nextest`, proving duplicate-free monotonic window event delivery across group checkpoints and clean snapshot resync after failed or skipped groups.

Non-goals: JSON parser fuzzing, serde schema validation, or standalone `.tla` specs.

## Plan

Decided 2026-12-11 (maintainer, `/quest-plan`):
- ✅ Run `moq-json` directly on `kla 0.4.0` (`Machine` + `Explore`), since the window and snapshot decoder/rollover state spaces are small and self-contained (rejected: waiting on `kla::history`).

Scope:

1. **Sliding window (`window/{decoder,encoder,consumer}.rs`)**:
   - Drive the real `window::Decoder` (or pure encoder+decoder pair) over arbitrary bounded histories of `Push`, `Pop`, group rolls (checkpoint headers), dropped/failed groups, and late joins.
   - Prove `StrictIndexOrder` (emitted `Push` indices strictly increase with no duplicates across group rolls), `RangeMatchesReconstructed` (`decoder.range()` matches the oracle window after draining queued events), and `GapAccountingExact` (every record pushed and evicted while behind surfaces in `Skip`, never silently missing or double-counted).
2. **Snapshot (`snapshot/{decoder,encoder,consumer}.rs`)**:
   - Model group rolls, snapshot + delta frames, mid-group frame decode errors, group transport loss/aborts, and interleaved `poll_next` vs `poll_latest` calls.
   - Prove `DecodeErrorDiscardsPartialGroup` (a frame decode error discards any accumulated revision in `poll_latest` and never applies later deltas to stale state), `TransportLossPreservesValidPrefix` (if `poll_latest` already decoded a valid revision before transport loss ends the group, it may return that revision while still resyncing from a fresh snapshot on the next group), and `LatestNeverRewinds` (observed states are monotonic in publisher revision order).
3. Verify witness reachability (`find`) for rollover, failed-group recovery, and `Skip` paths. Fix small non-breaking root causes inline; file reproducible fix quests for larger ones.

Public API: none. Wire: none.
