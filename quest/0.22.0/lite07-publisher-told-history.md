# [M] Keep what a lite-07 publisher told its subscriber across range moves

## Goal

For a subscription's life, a Rust `lite-07` publisher (`rs/moq-net`) never reopens a Group Stream for or renames a start it already delivered or named when ranges move, still closes cleanly after subscriber FIN once every start is accounted for, and keeps per-subscription memory bounded. Add matching JS regression tests in `js/net` (which already keeps told wire history separately and passes all three repros).

Boundaries:

- Keep gap retirement intact for in-process (non-wire) readers whose re-reads are harmless under same-identity rules.
- No public API or wire changes (`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes).

## Plan

Decided (triage of [moq-dev/moq#13861](https://github.com/moq-dev/moq/issues/13861)): ✅ fix `Record::retire` for wire-publishing readers in `rs/moq-net` by preserving delivered keys and told runs under an explicit memory bound rather than disabling retirement globally (which would let moving ranges leak unbounded record state for in-process readers) or adding a duplicate side table inside `TrackRun` (which would drift from `Record`'s folding and `told_covered` accounting).

### 1. Root cause

- On a track with unsettled gaps (a publisher holding `track::Requests` and leaving gap fills unanswered), moving a subscription's ranges triggers `Record::settle_with` -> `Record::retire` -> `Record::forget_outside` (`rs/moq-net/src/model/record.rs:490,632-708`).
- `forget_outside` removes keys outside the current ranges from both `self.delivered` and `self.reported` (`record.rs:703-704`). That works for in-process readers ("a group handed out there before may be handed out again, which the same identity makes harmless"), but violates `lite-07`'s wire contract enforced by `TrackRun` (`rs/moq-net/src/lite/publisher/run.rs:1365,1569,1828-1869`):
  - Re-widening over a forgotten delivered group opens a second Group Stream for the same Group Start.
  - Finishing the track over forgotten delivered groups names them in `SUBSCRIBE_DROP` after delivery.
  - Declaring the remaining gaps skipped after subscriber FIN leaves `self.track.told_covered(self.floor)` false because the forgotten keys are no longer marked told, keeping the Subscribe Stream open until the track ends.
- Note that `js/net` (`Subscriber.#wireRecord` / `#reported` in `js/net/src/track.ts:6802-6827` and `js/net/src/lite/publisher.ts:1972`) already keeps wire-told history separately from range moves and passes all three repros.

### 2. Preserve told runs and delivered keys for wire-publishing records (`rs/moq-net`)

- **Distinguish wire-publishing records from in-process readers (`rs/moq-net/src/model/record.rs`, `track/subscriber.rs`, `resume/subscriber.rs`, `resume/reader.rs`, `lite/publisher/run.rs`)**:
  - Do **not** key off `Standing::reports` (`cursor.drops.is_some()` at `subscriber.rs:1036`): ordered in-process readers (`rs/moq-net/src/model/track/ordered.rs:495`) and individual resume route copies (`rs/moq-net/src/model/resume/reader.rs:2133`) also poll drops and therefore have `cursor.drops.is_some()`, yet must keep gap retirement intact so moving ranges do not retain obsolete gaps or trip `MAX_GAPS`.
  - Add an explicit wire-history retention mode on `Record` / `Standing` (enabled only on the wire publisher's own subscription record via `TrackRun::new`, e.g. on `Subscriber` alongside `.parked()`): when enabled, `Record::retire` (`record.rs:632-708`) must **not** erase delivered keys or wire-reported (`self.reported`) runs via `forget_outside`. Keep `Record::retire` intact for in-process readers (including `Ordered` readers) and individual route copies.
  - Apply the explicit wire-history mode to **both** `Inner::Plain` (`rs/moq-net/src/model/track/subscriber.rs:1021-1052`) and `Inner::Resume`'s logical record (`rs/moq-net/src/model/resume/subscriber.rs:933-975`), while leaving per-copy records inside `resume::Reader` (`rs/moq-net/src/model/resume/reader.rs:1446,1480,1611`) in normal retiring mode:
    - Confirm a capped or replaced route copy retiring gaps (see `a_returning_route_hands_out_a_group_its_capped_copy_retired` in `rs/moq-net/src/model/resume/test.rs:3077`) never causes the logical `lite-07` publisher record to forget delivered or wire-named starts, while per-copy gap retirement remains bounded across switches.
- **Enforce an explicit memory bound (`rs/moq-net/src/model/record.rs`)**:
  - Because a wire-publishing record retains delivered and reported runs across range moves instead of forgetting them, extend `Record`'s gap/run bound (`MAX_GAPS` / `MAX_RUNS` = 4,096 in `record.rs:28,530-605`) so retained gaps between kept delivered/reported runs are counted against the same `MAX_GAPS` ceiling (`Room::Exceeded` -> `Error::Stream(StreamError::Cancel)`). A peer that moves ranges across thousands of unsettled gaps cannot grow record memory unboundedly (per `AGENTS.md` bounds rule).
  - Verify `Fold::Debt` and `Fold::Immutable` (`record.rs:725+`) still compact contiguous delivered/final-reported runs normally and never drop wire-told history above `self.floor`.

### 3. Tests and verification

- **Unit tests (`rs/moq-net/src/model/record/test.rs`, `rs/moq-net/src/model/resume/test.rs`)**:
  - Split `moved_ranges_retire_the_gaps_they_left` (`record/test.rs:367`) by reader type: verify in-process readers (including drop-polling `Ordered` readers and per-copy records) still retire moved gaps and forget outside keys, while wire-publishing records with wire-history mode enabled retain delivered and reported runs across moves and trip `MAX_GAPS` (`limit_gaps`) once retained open gaps exceed the bound.
  - Keep `a_returning_route_hands_out_a_group_its_capped_copy_retired` (`resume/test.rs:3077`) and `a_front_reader_retires_the_gaps_its_ranges_left` (`resume/test.rs:7311`) green for in-process readers, and add a front/route-switch wire-reporting test confirming told history survives range moves and route switches.
- **Rust `lite-07` regression tests (`rs/moq-net/src/lite/publisher/tests.rs` / `accounting_model.rs`)**:
  - Reproduce all three scenarios from [#13861](https://github.com/moq-dev/moq/issues/13861) (gap fills left unanswered):
    1. **Sent again**: groups `0, 3, 6, 9, 12`, `SUBSCRIBE None..None`, replace with `Position(13)..None`, add `Position(10)..None`, add `None..None`, remove both; assert no Group Start opens a second Group Stream.
    2. **Named after delivery**: groups `0, 1, 3, 5`, `SUBSCRIBE Position(1)..Position(6)`, replace with `Position(5)..Position(6)`, add `Position(0)..Position(6)`, finish track; assert `SUBSCRIBE_DROP` never names already-delivered groups `1` or `3`.
    3. **Stays open**: same swap and back, subscriber FINs, publisher declares gaps `2` and `4` skipped; assert publisher FINs immediately without waiting for track end.
  - Add a deterministic seeded randomized script test (covering range add/replace/remove over tracks with unsettled gaps, matching the randomized check described in `#13861`) asserting no duplicate Group Streams, no post-delivery `SUBSCRIBE_DROP`, and clean FIN once covered (shrink iteration count under `cfg(miri)` per `rs/moq-net/AGENTS.md`).
- **JS regression tests (`js/net/src/lite/publisher.test.ts`)**:
  - Add regression tests for all three scenarios from `#13861` so JS wire-told history never regresses.
- Run `just check`, `just api-diff --deny --changed=origin/main`, and `just test interop --all`.

Public API: none (behavior-only bug fix). Wire: none (enforces existing `moq-lite-07` invariants).

## Closes

- [#13861](https://github.com/moq-dev/moq/issues/13861)

## Related

- [Reopen folded OLD runs and floor-skipped groups when widening Max Delay](/quest/0.22.0/reopen-folded-old-groups.md) - touches overlapping `Record` folding and `SUBSCRIBE_OLD` accounting in `rs/moq-net`
