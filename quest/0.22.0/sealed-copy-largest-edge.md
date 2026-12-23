# [M] Store largest known position on sealed copies so live joins fetch the missing tail

## Goal

Close [#13128](https://github.com/moq-dev/moq/issues/13128) across `rs/moq-net` and `js/net`: store the track's largest known group position separately from cached slots (advanced only by actual groups received or upstream `SUBSCRIBE_START.largest` reports, never synthesized from `SUBSCRIBE_END`), and treat `Outcome::Sealed(end)`'s declared exclusive `end` as an unknown-tail bound whenever no held group reaches `end` and no skips prove the gap is empty, so a `Sealed` copy closed by a bounded subscription (e.g. holding groups `0` and `2000` when `SUBSCRIBE_END` declared `8001`) recovers the missing final group (`7000` or `8000`) from upstream before answering a live join instead of answering `START 2000, largest 2000` and `DROP 2001..8001`.

Boundaries and non-goals: do not add `demand.joins` or `track::Producer::answer_join` probing to `FinishedServe` (that per-`Min Age` join-placement machinery is deleted by [drop-lite-07-min-age](/quest/0.22.0/drop-lite-07-min-age.md)); keep `phase = "additive"` (`just api-diff --deny` passes) and zero wire changes.

## Plan

Decided 2026-12-23 (maintainer, triaging [#13128](https://github.com/moq-dev/moq/issues/13128)):

- ✅ Track the largest known timestamp/position separately from cached groups so a sealed copy missing its final group never mistakes its highest cached group for the track's live edge or final group, without adding `demand.joins`/`answer_join` plumbing (rejected: plumbing `FinishedServe` `demand.joins` + `answer_join` per the issue's original suggestion; closing `#13128` as won't-fix).

### 1. Track largest known position beyond cached slots (`rs/moq-net` and `js/net`)

- **`rs/moq-net/src/model/track/state.rs`**:
  - Today, `TrackState::largest()` (`state.rs:5053`) derives the largest position purely from cached groups (`self.newest()`), and `TrackState::largest_settled()` (`state.rs:4612`) treats `Outcome::Sealed(_)` as `filled = true` unconditionally even when the bounded subscription that sealed the copy never covered the tail up to `end`.
  - Store the largest known group `Position` on the track state separately from cached slots, advancing it **only** from actual groups received or upstream `SUBSCRIBE_START.largest` reports (never synthesizing a fake group key `end - 1` from `SUBSCRIBE_END`, since `SUBSCRIBE_END` is an exclusive end bound and the actual final group may start earlier, e.g. group `7000` ending at `8001`; fabricating `8000` would permanently stick the monotonic largest above the real final group and stall downstream relays waiting for `8000`).
  - Treat `Outcome::Sealed(end)`'s declared exclusive `end` solely as a "tail unknown" check: do not report `largest_settled()` or resolve a live join locally against the highest cached group when no held group reaches `end` and no publisher skips prove `past_held..end` was never produced while a fill/probe handler (`FinishedServe`) is still attached.
- **`rs/moq-net/src/lite/subscriber.rs` (`FinishedServe`, `subscriber.rs:5976-6140`)**:
  - When a live join arrives on a `Sealed` copy whose tail below `end` is unheld, have `FinishedServe` probe/fetch the missing tail from upstream (using the existing `Time(end - 1)` containment probe / range-fill recovery path rather than `demand.joins` / `answer_join`), discovering and populating the real final group (whether its start is `7000` or `8000`) and updating the track's largest known position from that real group before the viewer's `SUBSCRIBE_START` is answered.
  - If the upstream fill/probe fails or reports the tail was skipped/dropped, settle the join cleanly against the actual final group (or surface the error) without hanging.
- **Mirror in `js/net`** (`js/net/src/track.ts`, `js/net/src/lite/subscriber.ts`):
  - Apply the same largest-known-position tracking and `Sealed` missing-tail recovery so JS relays match Rust behavior.

### 2. Verification

- Add deterministic integration regression tests in `rs/moq-net/tests/integration/` and `js/net/src/lite/` reproducing [#13128](https://github.com/moq-dev/moq/issues/13128):
  1. Publisher creates groups `0` and `2000`; a bounded read (`Oldest..=2000`) warms the relay.
  2. Relay's live route drains (`GOAWAY`), leaving only the bounded subscription; publisher creates group `8000` and finishes at `8001` (`SUBSCRIBE_END 8001` + FIN seals the relay copy with only `0` and `2000`).
  3. A viewer joins live (`Start::LATEST`, `max = 0`, and also a finite-`max` live join): assert the relay answers `START 8000` and delivers group `8000` (matching a cold relay), rather than `START 2000` + `DROP 2001..8001`.
  4. Cover a final group whose start sits strictly below `end - 1` (e.g. group `7000` spanning `7000..8001` with `SUBSCRIBE_END 8001`) and assert `SUBSCRIBE_START` reports real largest `7000` (never fabricated `8000`) through a two-relay chain so downstream relays never stall.
  5. Also cover the case where `2001..8001` was actually skipped (never produced) and where upstream is unreachable/refuses the tail fill so the join never hangs.
- Run `just check`, `just api-diff --deny`, and `just test interop --all`.

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13128](https://github.com/moq-dev/moq/issues/13128)

## Related

- [Stop using Min Age on moq-lite-07 and delete relay join-placement state](/quest/0.22.0/drop-lite-07-min-age.md) - removes `demand.joins`/`answer_join` in `0.22.0`
