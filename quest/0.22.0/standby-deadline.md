# [S] Track real frame delivery and debt-free moments in standby deadlines

## Goal

A route-health standby moves a track only when a frame is currently owed and the stall has lasted for the full staleness budget without an intervening real frame delivery or a full budget spent debt-free (preserving carried stalls across brief stale-drop gaps per `a_gap_between_stale_and_new_reports_keeps_the_stall`), in both Rust (`rs/moq-net`) and JS (`js/net`).

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [#12805](https://github.com/moq-dev/moq/issues/12805)):

- ✅ Plan the fix as its own quest in both Rust and JS (rejected: folding into open PR [moq-dev/moq#12550](https://github.com/moq-dev/moq/pull/12550); closing as rare).

Note: [moq-dev/moq#12550](https://github.com/moq-dev/moq/pull/12550) rewrites the same standby functions and is currently open and conflicting; coordinate if it lands first, but do not block on it.

### Root cause and observed cases

Both implementations infer delivery progress solely from `(latest_group, committed_frames)` (`Consumer::progress` in `rs/moq-net/src/model/track/consumer.rs:178-193`; `hooks.cachedProgress` in `js/net/src/track.ts:2753-2758`), which returns `None` / `undefined` whenever the newest group only has a header. In addition, the JS judge (`Standby::verdict` in `js/net/src/standby.ts:275-350`) wakes only on alternate reports, budget updates, or its timer, never when the active copy changes.

Three failure modes to eliminate:

1. **Older payload arrives while the newest group is only a header:** reproduced in JS (declared `lagged` at 2000 ms when 3950 ms is right); still open in Rust by code inspection (`rs/moq-net/src/model/standby.rs:218-240,299-350`).
2. **Debt clears between polls:** reproduced in JS (declared `lagged` at 3000 ms when 5000 ms is right). In Rust, [moq-dev/moq#12780](https://github.com/moq-dev/moq/pull/12780) wired `waiter` through `copy.progress(waiter)` (`rs/moq-net/src/model/standby.rs:310`), which looks fixed for `latest_group` commits by reading, though older-group settlement still needs waking and test coverage.
3. **Healthy track with single-frame groups falsely called `lagged` (not in the original issue, reproduced in JS):** when the alternate's report lands between the copy's group header and its frame on each group, JS fires `lagged` at 2012 ms while the copy is never more than ~3 ms behind. Repro recipe using the fixture in `js/net/src/standby.test.ts`: for each group, open the copy's group, advance, have the alternate write and finish it, advance 2 ms, then have the copy write and finish it; repeat every 20 ms.

### Approach

- **Report delivery vs give-up from settling:** change `Evidence::settle` (`rs/moq-net/src/model/standby.rs:218-232`, `js/net/src/standby.ts:115-128`) and the copy query it calls (`TrackState::owed_from` in `rs/moq-net/src/model/track/state.rs:29-48`, `Consumer::owed_from` in `rs/moq-net/src/model/track/consumer.rs:164-171`, `hooks.cachedOwed` in `js/net/src/track.ts:2752`) so settling reports whether an owed frame was actually delivered by the copy versus given up (dropped, skipped, aborted, or outside its feed). Clear the carried stall (`Stall::Clear` in Rust, `stall = undefined` in JS) on real delivery (and when a full budget elapses debt-free), while keeping `Stall::Gap` across stale drops where nothing was delivered.
- **Wake the judge when the copy changes:**
  - In JS (`js/net/src/standby.ts` and `js/net/src/track.ts`), wake `Standby::verdict` when the copy commits a frame or otherwise settles owed state, so debt-free moments and deliveries are observed at the exact instant they happen rather than on the next alternate report or deadline.
  - In Rust (`rs/moq-net/src/model/standby.rs`, `rs/moq-net/src/model/origin.rs:7361`, and `rs/moq-net/src/model/track/consumer.rs`), verify that `waiter` is registered on any copy state change that can deliver or clear owed frames (including older groups while a newer group has only a header), not only `latest_group` commits.
- **Tests:** add deterministic simulated-time unit tests for all three cases above in both Rust (`rs/moq-net/src/model/standby/tests.rs`) and JS (`js/net/src/standby.test.ts`), and confirm existing standby/route-health tests keep passing.

Public API: none. Wire: none.

## Closes

- [#12805](https://github.com/moq-dev/moq/issues/12805)
