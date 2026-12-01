# [L] Make unaccounted producer groups impossible and unify local and relay cache parity

## Goal

A `moq-net` (Rust and `@moq/net`) publisher can never leave groups unaccounted for, and local, cold-relayed, and warmed-relayed readers deliver identical content and gaps regardless of what a copy happens to hold in cache.

Non-goals: changing the `moq-lite-07` wire format; changing non-`07` legacy anchor emulation (handled separately by [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md)).

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes):

- ✅ Place in `m2` gating [lite07-wire-invariants](/quest/m2/lite07-wire-invariants/README.md) and [lite07-finalize](/quest/m2/lite07-finalize.md) so formal verification checks the fixed state machine before `lite-07` freezes (rejected: parallel in `m2`; `m3`). Narrowed 2026-11-30 to the epic's cache and proven-gap soundness and per-range accounting children.
- ✅ Absorb and replace `quest/m1/created-first-group-relay-parity.md` and `quest/m1/relayed-refused-fill-gap.md`, and close [moq-dev/moq#9830](https://github.com/moq-dev/moq/pull/9830) (which left the no-handler case hanging and added legacy `lite-06` `Owed` workarounds).

Decided 2026-11-30 (maintainer, [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961#issuecomment-7283411182), amended by [#issuecomment-7283417037](https://github.com/moq-dev/moq/pull/9961#issuecomment-7283417037)). This supersedes the 2026-11-29 choice to keep `Producer::create_group`:

- ✅ A key below a created group is owed only while the track holds a `Requests` handle that could still produce it. Without one, the keys below are skipped, and a later create of a skipped key fails with `Skipped` (rejected: allowing a late lower create).
- ✅ `track::Producer` is append-only: `append_*`, `write_frame`, an in-order skip that appends a gap at the head, and `finish`. `create_group`, `create_frame`, `claim_group` and out-of-order `drop_groups` move to `Requests`. This is mirrored in Rust, JS, moq-ffi and libmoq as a breaking change (rejected: a runtime rule only; an opt-in `track::Random` handle; expiring gaps by max-age).
- ✅ moq-stats gives each publisher a new track name and appends (rejected: appending and skipping below; holding `Requests` to answer NotFound). Superseded for presence and prefix tracks by the decision below.
- ✅ This quest owns `quest/m1/created-first-group-relay-parity.md`; its repro is a harness case. Draft [moq-dev/moq#9826](https://github.com/moq-dev/moq/pull/9826) was closed as superseded by the harness.

- Decided 2026-11-30 (maintainer, /quest-run, [#issuecomment-7295050722](https://github.com/moq-dev/moq/pull/9961#issuecomment-7295050722)): ✅ moq-stats presence and prefix tracks keep their plain names (`<label>/presence.json`, `<path>/prefix.json`) and are time-keyed by wall-clock timestamps. Each new hold starts a new group keyed by the current wall-clock time, so it never reuses an identity an earlier hold used, even after the publisher dropped the track and forgot its state. Within each group, frames start at 0. Rust and JS are updated together, with their docs (rejected: epoch names listed like bucket tracks; holding each name for the broadcast's life; requester-chosen names).
- Decided 2026-11-30 (maintainer, /quest-run after /quest-advice, [#issuecomment-7296225724](https://github.com/moq-dev/moq/pull/9961#issuecomment-7296225724)): ✅ `track::Producer::start_at` becomes crate-internal session plumbing (SUBSCRIBE_START). `Producer::drop_to(end, err)` is the head counterpart of `skip_to(end)`, mirroring lite-07's SKIP and DROP verdicts, in Rust, JS, moq-ffi and its wrappers, and libmoq. An append or `skip_to` no longer overwrites an explicit drop below it with a skip, in Rust and JS. moq-archive drops its `start_at` call, since it holds `Requests`. A re-held moq-stats presence or prefix track calls `drop_to(first_ms, NotFound)` before its first append; moq-stats refuses intervals under 1 ms and never reuses a group key within the same millisecond across re-holds. Differential tests cover direct, cold-relay and warmed-relay reads (rejected: a creation-time start floor; patching `start_at` to bound the skips; accepting the findings). This supersedes the plan to have `start_at` start a publisher's skip accounting.
- Decided 2026-11-30 (maintainer, /quest-run, [#issuecomment-7295050722](https://github.com/moq-dev/moq/pull/9961#issuecomment-7295050722)): ✅ the review's Codex findings 2-5 are follow-ups in Remains: JS evicted-history not-found timing, a JS 0-hop reader missing fill-refusal gaps, skip-expiry re-creation, and archive hole verdicts (rejected: fixing the JS gaps in this PR; `/quest-advice`).
- Decided 2026-12-01 (maintainer, /quest-run, [#issuecomment-7303014780](https://github.com/moq-dev/moq/pull/9961#issuecomment-7303014780)): ✅ one dropped_span per track; exact fill-drop records move to an m3 quest ([exact-fill-drops](/quest/m3/exact-fill-drops.md)) (rejected for 0.22: exact records up to a cap; exact records with reserved track credit)
- Decided 2026-12-01 (maintainer, /quest-run, [moq-dev/moq#10103](https://github.com/moq-dev/moq/pull/10103)): ✅ keep this quest, unclaimed, for its Remains after [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) landed, and drop it from [group-skip-and-drop](/quest/m2/group-skip-and-drop/README.md)'s `## Required` (epic and model-and-api) so that work starts now; cache-gap-soundness, range-accounting, and front-drop-with-next-group keep waiting on the parity Remains (rejected: deleting it and filing the Remains as a new non-blocking quest; keeping everything blocked).

Caused by:
- [moq-dev/moq#9534](https://github.com/moq-dev/moq/pull/9534) - made only `append_group` skip below the first group while `create_group` left `0..K` unaccounted, causing local vs warmed-relay divergence.
- [moq-dev/moq#9639](https://github.com/moq-dev/moq/pull/9639) - left direct local readers skipping over holes that relayed readers asked a history handler for, and left `handlers == 0` open tracks hanging indefinitely.

Progress in [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961):

- Done:
  - The append-only producer and `Requests` writer in Rust, JS, moq-ffi, libmoq, and every binding wrapper.
  - The owed-only-while-handled rule.
  - `append_group` accounting from 0.
  - Removal of the local-only `owed()`/`Cursor::passes` bypass.
  - The `SubFillRun` whole-group drop.
  - The own-publisher history range start.
  - Differential harnesses in Rust (`rs/moq-net/tests/integration/publisher_accounting.rs`) and JS (`js/net/src/publisher_accounting.test.ts`, with a `known` list of JS divergences).
  - Every downstream crate moved onto the new API.
- Remains:
  - Time-start parity across hops, with two cases left out of the Rust harness:
    - A time start inside an evicted group: relays read `group 4000, end`, while a direct read also names `gap 2500..3001 not found`. This is `Holdings::containing` falling back to an older cached group.
    - A time start before every group: a warmed relay reads only `group 11` of `group 10, group 11`. This is `Window::found`/`TrackRun::history_start`.
  - The `TrackState::reached_end` eviction dependence.
  - Frame-slice `NotFound` scoping cases.
  - OLD drops: an ordered front still passes a copy's OLD drops below a hand-out, because lite-06 sends skips as OLD. Decide whether lite-07, whose drops carry codes, should report them, and add an OLD harness case.
  - A received copy with no budget tells an ordered reader `gap 1..2 (not found)` for a key the feed still owes, then hands it that group later (`next_group_waits_on_an_owed_group_within_the_budget`).
  - JS divergences the JS harness pins in `known`:
    - The 0-hop origin path loses not-found gaps.
    - A relay copy, warm or cold, names evicted groups not found only after the finish.
  - Skip-expiry re-creation: once a skip the last handle's release recorded ages out of the cache, a new `Requests` handle can create a key that was skipped. A write boundary that outlives the skip record would refuse it.
  - Archive holes: a live replay skips the keys between archived entries, while a historical fill of the same hole reports it not found. The index stores entries only, so it cannot tell a skipped key from a lost one. Recording the source's skips in the index would let both paths answer the same.
  - Closing [moq-dev/moq#9830](https://github.com/moq-dev/moq/pull/9830), as decided.

Validation:
- Differential tests in Rust and JS comparing direct, cold-relay, and warmed-relay readers (both arrival and ordered, with and without a `Requests` handler, with out-of-order creates, appends, eviction, and ranges before the first group) asserting identical delivered groups and gaps.
- `just check`, `just test interop --all`, and the `verify-subscribe` and `verify-resume` models.

Public API: breaking. `track::Producer` loses `create_group`, `create_frame`, `claim_group`, `skip_groups` and `drop_groups` to `track::Requests`, gains `skip_to(end)` and `drop_to(end, err)`, and `start_at` becomes crate-internal. The same move applies in JS, moq-ffi, libmoq, and the wrappers. Wire: none (`lite-07` already specifies that a publisher accounts for every start in an asked range).

## Related

- [A front's ordered reader reports a drop that lands with the group above it](/quest/m2/front-drop-with-next-group.md) - unblocked once direct and relayed readers report the same gaps
