# [L] Make unaccounted producer groups impossible and unify local and relay cache parity

## Goal

A `moq-net` (Rust and `@moq/net`) publisher can never leave groups unaccounted for, and local, cold-relayed, and warmed-relayed readers deliver identical content and gaps regardless of what a copy happens to hold in cache.

Non-goals: removing or restricting `Producer::create_group` (public API stays non-breaking); changing the `moq-lite-07` wire format; changing non-`07` legacy anchor emulation (handled separately by [lite06-refuse-anchors](/quest/m2/lite06-refuse-anchors.md)).

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes):

- ✅ Keep `Producer::create_group` and make `handlers == 0` (no `Requests` handle grabbed) immediately return `NotFound` for any key the live feed cannot fill (evicted groups, gaps past `finish()`), while leaving undeclared gaps on an open `create_group` producer pending until delivered, skipped, dropped, passed by `append_group`, or finished, and making `append_group` skip from `0` on the first append even if `create_group` ran earlier (rejected: breaking API restricting `Producer` to monotonic `append_group`/`write_frame` only and moving out-of-order creation onto `FillGroups`).
- ✅ Place in `m2` gating [lite07-wire-invariants](/quest/m2/lite07-wire-invariants.md) and [lite07-finalize](/quest/m2/lite07-finalize.md) so formal verification checks the fixed state machine before `lite-07` freezes (rejected: parallel in `m2`; `m3`).
- ✅ Absorb and replace `quest/m1/created-first-group-relay-parity.md` and `quest/m1/relayed-refused-fill-gap.md`, and close [moq-dev/moq#9830](https://github.com/moq-dev/moq/pull/9830) (which left the no-handler case hanging and added legacy `lite-06` `Owed` workarounds).

Caused by:
- [moq-dev/moq#9534](https://github.com/moq-dev/moq/pull/9534) - made only `append_group` skip below the first group while `create_group` left `0..K` unaccounted, causing local vs warmed-relay divergence.
- [moq-dev/moq#9639](https://github.com/moq-dev/moq/pull/9639) - left direct local readers skipping over holes that relayed readers asked a history handler for, and left `handlers == 0` open tracks hanging indefinitely.

Scope and root causes to fix in Rust (`rs/moq-net/src/model/track.rs`, `rs/moq-net/src/model/track/{miss,fill}.rs`, `rs/moq-net/src/model/subscription/window.rs`, `rs/moq-net/src/lite/publisher.rs`) and JS (`js/net/src/track.ts`, `js/net/src/window.ts`, `js/net/src/lite/publisher.ts`):

1. **No `Requests` handle (`handlers == 0`) resolves unfillable misses as `NotFound` immediately while keeping live `create_group` gaps pending:**
   - On a local track with `handlers == 0`, any key the live feed cannot fill (a group already produced and evicted, matching `main`'s existing `arrivals.accounted` behavior in `rs/moq-net/src/model/track/miss.rs:2199-2205` because a producer without `Requests` receives no miss notification and cannot be waited on indefinitely, or any unproduced key once the track finishes) resolves immediately as `NotFound` everywhere identically instead of parking in `self.deferred` waiting for `fills.has_handlers()` (`miss.rs:1368-1373`). Producers that recreate evicted groups on demand grab `Requests` (`handlers > 0`).
   - Undeclared gaps on an *open* `create_group` producer with `handlers == 0` (e.g. `create_group(2)` and `create_group(5)` before `create_group(4)`) stay pending identically for both direct and relayed readers until the producer creates them, calls `skip_groups`/`drop_groups`, calls `append_group`, or calls `finish()`, so a valid out-of-order `create_group` is never suppressed by a premature `NOT_FOUND` on `TrackRun`.
   - When a publisher grabs `Requests` (`handlers > 0`), every missed key goes to `Requests` for both local and relayed readers, and dropping `FillGroups` (or dropping the last `Requests` handle) resolves unanswered keys as `NotFound`.
2. **`append_group` / `write_frame` always accounts from `0`:**
   - `TrackState::appended()` (`track.rs:2283-2307`) currently computes `from = self.appended.or(first_produced).or(own_0)`, so a `create_group(K)` followed by `append_group(M)` leaves `0..K` unskipped. Skip unproduced keys from `0` on the first append even if `create_group` was called earlier.
3. **Eliminate local vs remote and cache-state divergence:**
   - Remove local-only read bypasses where `TrackState::owed()` (`track.rs:4512`) returns `None` on `!anchors.received()` and `Cursor::passes()` (`track.rs:11896`, `12044`) lets local ordered readers skip over holes and evicted groups that relayed readers wait on or report as gaps.
   - Fix warmed vs cold relay parity: when a relay's `SubFillRun` receives `SUBSCRIBE_DROP(NotFound)` upstream, forward the verdict to the requesting reader and record it on `TrackState::drops` only at the scope the upstream answer proves (whole-group vs frame-slice, never recording a frame-slice refusal starting at frame 0 or frame `N` as a track-wide drop that could reject a different slice from cache), and ensure `Window::found` (a floor-zero empty lookup starts at `time + 1`) and `TrackRun::history_start` (answering a history range at its own start whenever it has drops to name, never empty) match across direct, cold-relay, and warmed-relay readers in Rust and JS.
   - Remove cache-eviction dependence in `Holdings::containing()` (`track.rs:1409`, which falls back to an older cached group when the containing group was evicted and toggles `Unknown` vs `Before` on `lookup.is_empty()`) and `TrackState::reached_end()` (`track.rs:1859`, which shrinks when `newest` is evicted from `lookup`). Only answer from cache when confident the cache proves what upstream would answer; otherwise ask/fill.

Progress in [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) (Rust):

- Done:
  - Item 2.
  - Item 1's open-track pending rule and its dropped-fill `NotFound`.
  - Item 3's `owed()`/`Cursor::passes` bypass removal and the `SubFillRun` whole-group drop.
  - An ordered front reports what its copy gave up below a hand-out.
  - A refused own-publisher key no longer parks an ordered reader.
  - The Rust differential test `rs/moq-net/tests/integration/publisher_accounting.rs`.
- Remains:
  - The JS mirror past `appendGroup`.
  - `Holdings::containing`/`reached_end` eviction dependence.
  - `Window::found`/`TrackRun::history_start` parity.
  - Frame-slice `NotFound` scoping cases.
  - Item 1's dropped last `Requests` handle: it should resolve unanswered keys as `NotFound`, but the keys stay owed. The unit test `a_local_ordered_reader_ends_its_wait_however_a_handler_answers` pins that current behavior, not the planned one.
  - Four regressions no Waiting choice fixes, most likely from the `Cursor::passes` removal:
    - moq-audio `a_gap_trims_the_warmup_the_history_leaves`
    - moq-audio `warmup_trims_the_join_without_trimming_groups_or_declared_returns`
    - moq-audio `the_join_trim_stops_at_the_warmup_ceiling`
    - moq-transcode `a_time_start_in_a_pause_starts_at_the_end_of_the_group_before_it`
  - OLD drops: an ordered front still passes a copy's OLD drops below a hand-out, because lite-06 sends skips as OLD. Decide whether lite-07, whose drops carry codes, should report them, and add an OLD case to the harness.
  - A received copy with no budget tells an ordered reader `gap 1..2 (not found)` for a key the feed still owes, then hands it that group later (`next_group_waits_on_an_owed_group_within_the_budget`, read with `items()`). Not yet checked against `main`.
  - `just test interop --all`, plus the `verify-subscribe` and `verify-resume` models.
  - Whatever the Waiting decision below requires.
- Superseded or still to close:
  - Draft [moq-dev/moq#9826](https://github.com/moq-dev/moq/pull/9826) is superseded by this quest's harness.
  - Closing [moq-dev/moq#9830](https://github.com/moq-dev/moq/pull/9830) is still pending.

Validation:
- Differential tests in Rust and JS comparing direct, cold-relay, and warmed-relay readers (both arrival and ordered, with and without a `Requests` handler, with out-of-order `create_group`, `append_group`, eviction, frame-slice `NotFound` scoping, and ranges before the first group) asserting identical delivered groups and gaps (coalescing adjacent identical gaps).
- `just check` and `just test interop --all`.

Public API: none (behavior fix making `handlers == 0` immediately report `NotFound` instead of hanging, and aligning local/relay parity). Wire: none (`lite-07` already specifies that a publisher accounts for every start in an asked range; update `drafts/draft-lcurley-moq-lite.md` only if a range-start clarification is needed).

## Waiting

- Maintainer: the open-track rule leaves owed gaps between the groups of every in-order `create_group(timestamp, …)` producer. How should producers account for them? On base, local and warmed readers pass these gaps silently, and a cold relay passes some and reports others `NotFound`, depending on hops. Head makes every reader wait, so local ordered readers in moq-hls, moq-mux, moq-archive, moq-ffi, and moq-transcode stall (64 workspace test failures that turn green with the own-publisher arm of `owed()` off). No call site has been switched yet to test the recommendation.
  - Migrate in-order producers to `append_group` in this quest (Recommended) - the rule stays as decided and every reader agrees. Switch in-order production call sites (moq-mux `container/writer.rs`, libmoq and moq-ffi publish, moq-hls export, moq-audio decode, moq-cli play) site by site, since replays and copies (moq-e2ee, the archive consumer, mux `copy.create_group`) may truly be out of order. Behavior-breaking for outside `create_group` users, with an Impact note.
  - Land the parity fixes first, gating the open-track rule on a producer migration quest - unblocks lite-07 sooner, but local readers keep passing gaps that relays wait on until the migration lands.
  - Make in-order `create_group` skip the keys below it - no migration, but out-of-order `create_group`, which the Plan kept, is lost.

## Related

- [A front's ordered reader reports a drop that lands with the group above it](/quest/m2/front-drop-with-next-group.md) - unblocked once direct and relayed readers report the same gaps
- [Enforce proven lite-07 accounting, unified non-07 wait timer, and sound idle and live-join completion](/quest/m2/moq-net-proven-tail-and-idle.md) - sibling `TrackState` root-cause fix
- [Test an oldest reader behind a relay copy a latest reader filled first](/quest/m4/time-keyed-warmed-relay-test.md) - appended-group parity test
