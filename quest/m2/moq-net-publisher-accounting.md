# [M] Make unaccounted producer groups impossible and unify local and relay cache parity

## Goal

A `moq-net` (Rust and `@moq/net`) publisher can never leave groups unaccounted for, and local, cold-relayed, and warmed-relayed readers deliver identical content and gaps regardless of what a copy happens to hold in cache.

Non-goals: changing the `moq-lite-07` wire format; changing non-`07` legacy anchor emulation (handled separately by [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md)); the `@moq/net` divergences its harness pins in `known`, split to [js-publisher-accounting-parity](/quest/m3/js-publisher-accounting-parity.md).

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
- Decided 2026-12-01 (maintainer, /quest-run, [moq-dev/moq#10103](https://github.com/moq-dev/moq/pull/10103)): ✅ keep this quest, unclaimed, for its Remains after [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) landed, and drop it from group-skip-and-drop's `## Required` (epic and model-and-api) so that work starts now; cache-gap-soundness, range-accounting, and front-drop-with-next-group keep waiting on the parity Remains (rejected: deleting it and filing the Remains as a new non-blocking quest; keeping everything blocked).

Caused by:
- [moq-dev/moq#9534](https://github.com/moq-dev/moq/pull/9534) - made only `append_group` skip below the first group while `create_group` left `0..K` unaccounted, causing local vs warmed-relay divergence.
- [moq-dev/moq#9639](https://github.com/moq-dev/moq/pull/9639) - left direct local readers skipping over holes that relayed readers asked a history handler for, and left `handlers == 0` open tracks hanging indefinitely.

Progress:

- Done in [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961): the append-only producer and `Requests` writer in Rust, JS, moq-ffi, libmoq, and every binding wrapper; the owed-only-while-handled rule; `append_group` accounting from 0; removal of the local-only `owed()`/`Cursor::passes` bypass; the `SubFillRun` whole-group drop; the own-publisher history range start; the differential harnesses (`rs/moq-net/tests/integration/publisher_accounting.rs`, `js/net/src/publisher_accounting.test.ts`, with a `known` list of JS divergences); every downstream crate on the new API.
- Done in [moq-dev/moq#10178](https://github.com/moq-dev/moq/pull/10178):
  - Time-start parity across hops. A time start reaching back past every group the publisher holds answered SUBSCRIBE_START at the next group held while naming the lost keys below it, so relays passed over them. Both initial and update-added ranges now start at the first key the source names from that time (`SourceStart::Named`). Both time-start cases are back in the Rust and JS harnesses; a time start before every group already matched on every path.
  - Frame-slice `NotFound` scoping: [moq-dev/moq#10112](https://github.com/moq-dev/moq/pull/10112) and [moq-dev/moq#10138](https://github.com/moq-dev/moq/pull/10138) made a lite-07 `SUBSCRIBE_DROP` subscription-scoped and record nothing track-wide, and a drop answering a slice fill refuses only that request. A unit test now pins it (`a_dropped_suffix_fill_refuses_only_its_own_fetch`).
  - The no-budget owed gap no longer reproduces: a zero-budget ordered reader of a received copy passes the owed key and reports it `old` once it lands, never `not found` followed by the group. That already held on #9961's merge commit.
  - `TrackState::reached_end`: eviction only shrinks it (a newest group no longer held whole), which moves an exact bounded read from fills to an upstream subscription. Both deliver what upstream holds, so what a read gets does not depend on it.
  - [moq-dev/moq#9830](https://github.com/moq-dev/moq/pull/9830) is closed.
  - Split to m3, since nothing before the cut needs them: the JS divergences ([js-publisher-accounting-parity](/quest/m3/js-publisher-accounting-parity.md)), skip-expiry re-creation ([skip-record-expiry](/quest/m3/skip-record-expiry.md)), and archive holes ([archive-hole-verdicts](/quest/m3/archive-hole-verdicts.md)).
- Remains:
  - A time start reaching back over a recorded drop. With `drop_groups(0..3000)`, then appends at `4000` and `5000`, a range from time `2500` reads `gap 0..3000 not found` directly but `gap 2500..3000 not found` through a relay. A direct read's window reaches back to key 0 and reports recorded drops from there, but asks misses only from the time (`Span::reads`). A lite-07 publisher can answer such a range only at one key: answered at `0`, a warmed one-hop relay's ordered reader hangs after the gap, since the relay takes group 0 to contain the time; so `SourceStart::Named` never goes below the time. Report recorded drops from the time too (the drop cursor reads `Window::groups`, not `Window::missable_groups`), then add this case to both harnesses.
  - A relay's ordered reader hangs when a lite-07 publisher answers a time start below its time at a key it drops, as above. Any publisher may send that answer, so the relay must not wait on a group the answer names but never delivers.
  - OLD drops, which wait on the decision below. Since [moq-dev/moq#10138](https://github.com/moq-dev/moq/pull/10138), lite-07 names staleness with its own `SUBSCRIBE_OLD`, carrying the `Max Age` it was judged by (`Hole::Old { max_age: Some(_) }`), while every drop before lite-07 reads as superseded with no budget (`Hole::Old { max_age: None }`). So the old reason for passing them, that lite-06 sends skips as OLD, holds only before lite-07. A live join reaching back past every group (`Start::Live { min: None, max: 1.5 s }`) over appends at `0, 1000, 2000, 3000, 4000` (time keys) shows the divergence:
  - A direct read reports the cached groups the join's `max` already expired: `gap 0..1 old, gap 1000..1001 old, group 2000, group 3000, group 4000` (as the local `a_cached_group_the_seek_passes_as_stale_is_a_gap` expects).
  - A lite-07 publisher places the join past those groups (`TrackRun`'s `join_start`, as `Start::Live` documents), answering SUBSCRIBE_START at `2000`. A relay, cold or warm, reads `group 2000, group 3000, group 4000`. The warm copy is even sent `SUBSCRIBE_OLD` for `0..1` and `1000..1001`, but below its start.
  - In-range staleness agrees on every path today. With groups created at `2000` and `5000` through a held `Requests` handle, the stale owed keys `2001..5000` are passed with no gap, directly and through a relay. The relay's front drops its copy's `SUBSCRIBE_OLD 2001..5000` in `resume::Reader::take_drops_below`, which passes every `Old` run.
  - Once decided, add the live-join case to both harnesses. Build its subscription without the harness's `with_max`, which would replace the join's own budget.

Validation:
- Differential tests in Rust and JS comparing direct, cold-relay, and warmed-relay readers (both arrival and ordered, with and without a `Requests` handler, with out-of-order creates, appends, eviction, and ranges before the first group) asserting identical delivered groups and gaps.
- `just check`, `just test interop --all`, and the `verify-subscribe` and `verify-resume` models.

Public API: none for the Remains. Wire: none, unless the decision below moves where a lite-07 publisher starts a live join.

## Waiting

- Maintainer: should a lite-07 live join reaching back past every group report the groups its `max` already expired? A direct read reports each cached one as an `old` gap, but a lite-07 publisher starts the join past them, so a relayed read reports nothing (see Remains). One of the two must change for local and relayed reads to match.
  - Start past them everywhere (Recommended) - the local window places such a join where the publisher does, as `Start::Live` documents, so no path reports them; in-range staleness keeps passing on every path, as today. No wire change; a local reader stops seeing `old` gaps below its first fresh group, and `a_cached_group_the_seek_passes_as_stale_is_a_gap` changes.
  - Report them everywhere - the publisher starts the join at its reach-back start and names each expired group with `SUBSCRIBE_OLD`, and the relay front reports lite-07 OLD runs as `old` gaps. Costs up to two messages per expired group (an OLD plus the skip after it on a time-keyed track) on every such join, and changes what a lite-07 SUBSCRIBE_START means for a join.
  - Report them locally only - accept the divergence and pin it in the harness; it leaves a reader's gaps depending on its hop, which the Goal rules out.

## Related

- [A front's ordered reader reports a drop that lands with the group above it](/quest/m2/front-drop-with-next-group.md) - unblocked once direct and relayed readers report the same gaps
