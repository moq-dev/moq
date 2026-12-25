# [M] Expire bounded lite-07 live ranges against newer track groups past Range End

## Goal

A bounded live join (`Live` or `Joined` Anchor with an explicit `Range End`) in Rust (`rs/moq-net`) and JS (`js/net`) counts newer non-reset groups on the track past `Range End` toward subscriber `Max Age` expiration, matching `drafts/draft-lcurley-moq-lite.md`, while internal local cursor caps (`with_range` / `set_range` in Rust, `withRange` in JS) still keep unseen groups past the cap from expiring earlier groups and history ranges (`None`, `Time`, `Position`) remain unaffected.

Boundaries:

- Applies to both Rust (`rs/moq-net`) and JS (`js/net`) per `AGENTS.md` Cross-Package Sync.
- No public API or breaking wire changes (`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes); `drafts/draft-lcurley-moq-lite.md#expiration` already specifies expiration past `Range End`, and `drafts/draft-lcurley-moq-lite.md:960` is aligned if `SUBSCRIBE_OLD` relay settlement is updated alongside `expiry::settles`.

## Plan

Decided (maintainer, triage of [moq-dev/moq#13862](https://github.com/moq-dev/moq/issues/13862)): ✅ change Rust and JS code to match `drafts/draft-lcurley-moq-lite.md`, counting newer groups on the track past an explicit `Range End` toward a bounded live join's (`Live` / `Joined`) subscriber `Max Age`, while keeping internal cursor/credit caps unchanged (unseen groups past a local cap never expire earlier groups) and leaving history ranges (`None`, `Time`, `Position`) unaffected (they already have unlimited subscriber budget and expire only under `Publisher Max Age`). Ordered after [PR #13741](https://github.com/moq-dev/moq/pull/13741) ([finished-track-group-cut](/quest/0/finished-track-group-cut.md)) (rejected: changing the draft to match current `Servable` capping at `Range End`; forbidding explicit `End` on `Live` / `Joined` in `moq-lite-08-wip` now).

### 1. Root cause

- `drafts/draft-lcurley-moq-lite.md:421-434` (`#expiration`) defines a Group's successor as *"the next higher-start non-reset Group at this hop"* and expiration by arrival age / timestamp age against the hop's newer Groups, independent of `Range End`.
- In **Rust**, two layers restrict subscriber-budget drift to `Range End`:
  1. `Servable::of(&self.filter.window, &self.live)` (`rs/moq-net/src/model/track/cursor.rs:246,488-534,1654-1657`) and `TrackState::live_edge` / `successor` / `arrival` / `arrived_above` / `stale` (`rs/moq-net/src/model/track/state/expiry.rs:212,404-465,564-605`) restrict successor and live-edge lookups to the reader's `window.groups()` (capped by `Range::end` and excluding gaps between ranges).
  2. `TrackRun::new` (`rs/moq-net/src/lite/publisher/run.rs:283-285`) and `TrackRun::update` (`run.rs:445,1091`) also copy `groups.end()` / `self.requested.end()` into `self.cap` via `track.with_range` / `track.set_range` (`rs/moq-net/src/model/track/subscriber.rs:2357-2392`, setting `cursor.end_key`), which caps `Servable::below(cap)` even if `Servable` ignores `Range::end`.
- In **JS**, `Subscriber.#drift`, `#successor`, `#arrival`, `#departedAbove`, `#judges`, and `#after` (`js/net/src/track.ts:5826-5960`) restrict successor and presentation-edge lookups to `scope ?? this.#window` (bounded by `Range.end`) as well as `end = this.#cursor.peek().end` (`withRange` local cap). Note `js/net/src/lite/publisher.ts:1480,1544,1981` already omits `end` from `track.withRange`, passing only `{ start: { included: floor } }`.

### 2. Separate explicit `Range End` from local cursor caps in `rs/moq-net`

- **`rs/moq-net/src/model/track/cursor.rs` & `rs/moq-net/src/model/track/state/expiry.rs`**:
  - Stop restricting live-join subscriber `Max Age` drift (`Servable`, `Published`, `Cursor::update_servable` at `cursor.rs:1649-1677`, `resume::copy::Recover::window` at `rs/moq-net/src/model/resume/copy.rs:640-660`) by `window.groups()`'s `Range End` or inter-range gaps. Judge drift against all non-reset groups on the track below the local `with_range` / `set_range` cap (`cursor.end_key`, formerly `set_groups`), i.e. `Servable::ALL.below(cap)` (preserving `Servable::Run { start: 0, end: cap }` so unseen groups past a local credit or route-switch failover cap still never supersede earlier groups).
  - Verify `TrackState::aged_past` / `max_age_past` (`state/expiry.rs:584-620`) remains intact when `cap` (`end_key`) is `Some(_)`, and simplifies cleanly when uncapped (`Servable::ALL`).
  - Confirm history ranges (`None`, `Time`, `Position`) remain unaffected: their `Budget` is `Duration::MAX`, so they never expire for subscriber staleness and stay bounded only by `Publisher Max Age`.
- **`rs/moq-net/src/lite/publisher/run.rs`**:
  - On `lite-07` (`ctx.version.has_ranges()`), stop copying `Range End` (`groups.end()` / `self.requested.end()`) into the local cursor cap `self.cap` (`run.rs:283-285,445,1091`), mirroring `js/net/src/lite/publisher.ts:1480,1981` where `Window` already bounds which groups are delivered while leaving `with_range` / `set_range` free for internal local/credit caps. Verify pre-07 behavior (no ranges) stays unchanged.
- **`rs/moq-net/src/model/track/expiry.rs` (`settles` / `bound` / `settling`) & `drafts/draft-lcurley-moq-lite.md:960`**:
  - Update `settles` (`expiry.rs:41-85`) and `bound` (`expiry.rs:101-108`) for upstream `SUBSCRIBE_OLD` settlement now that bounded live joins expire against newer groups past `Range End`: settle a downstream live join with `Max Age <=` the upstream `SUBSCRIBE_OLD`'s `Max Age` whenever no local `with_range` / `set_range` cap hides newer groups (preserving `stale_cap` isolation for locally capped readers), and update `drafts/draft-lcurley-moq-lite.md:960` in the same PR to match `#expiration` (dropping the stale "and its Ranges cover every Group above the named start" clause that assumed `Range End` shielding).

### 3. Mirror in `js/net`

- **`js/net/src/track.ts` & `js/net/src/resume.ts`**:
  - In `Subscriber.#drift`, `#successor`, `#arrival`, `#departedAbove`, `#judges`, and `#after` (`js/net/src/track.ts:5826-5960`) and `resume.ts`'s mirrored expiry scope, measure live-join subscriber `Max Age` against all non-reset groups below `this.#cursor.peek().end` (the local `withRange` cap) rather than restricting to `this.#window` (`Range.end` / inter-range gaps).
  - Keep `#maxAgePast` (`track.ts:6024-6030`) checking `WHOLE` when `drift.end !== undefined` (local `withRange` cap), keep history ranges unaffected (`NO_MAX_DELAY`), and mirror any `settles` adjustment from Rust.

### 4. Reconcile PR #5929 tests, add `#13862` repros, and verify

- **Reconcile existing tests that pinned the old `Range End` shielding on live joins** (keeping history-range, `Publisher Max Age`, and `with_range` / `withRange` cap tests intact):
  - `rs/moq-net/src/model/track/test.rs`:
    - `a_live_join_ends_where_its_range_says` (`:1570-1589`): `Start::Time(1000)..=2000` still returns `[2000, 1500, 1000]`, while bounded `Start::live(Some(1s))` with `end = 4000` / `500` expires against the live edge at `5000`.
    - `a_range_behind_the_live_edge_keeps_its_newest_group` (`:8931-8948`), `a_bounded_range_refuses_its_last_group_past_max_age`'s `superseding(0)` subcase (`:8977-8980`), `a_gap_between_ranges_is_not_a_drift_edge` (`:9039-9072`), `a_held_group_is_judged_against_the_moved_run` (`:9077-9120`), and `the_first_arrival_retakes_a_pending_drift_snapshot` (`:9162-9199`): update or convert to test local `with_range` caps vs explicit `Range End` as appropriate, preserving history-range and `Publisher Max Age` assertions.
  - `js/net/src/track.test.ts`: audit and reconcile any mirrored tests, keeping `an untimed subscriber keeps to the newest group under its end` (`:4591-4597`, which uses `withRange({ end: { excluded: 3n } })`) passing for the local cap case and adding an explicit uncapped `Range End` assertion beside it.
- **Add deterministic `#13862` regression tests in both Rust (`rs/moq-net/src/lite/publisher/tests.rs`, `model/track/test.rs`) and JS (`js/net/src/lite/publisher.test.ts`, `track.test.ts`)**:
  - Exact `#13862` repro: publish groups `1`, `2`, leave `3` open; `SUBSCRIBE Joined(1, 0, Max Age 1000 ms)..Position(4, 0)` (and bounded `Live`); publish group `4`, advance simulated clock 2 s, write to group `3`; assert group `3`'s stream resets with `OLD` at 1 s (matching `End = None`).
  - `SUBSCRIBE_UPDATE` narrowing an open live range to a bounded range ending at `Position(4, 0)`; assert group `3` still resets with `OLD` once group `4` ages past `Max Age`.
  - `Max Age = 0` bounded live join behind the live edge; assert groups behind newer track groups expire immediately as `SUBSCRIBE_OLD`, while a local `with_range` / `withRange` cap still keeps unseen groups past the cap from expiring earlier groups, and history ranges (`None`, `Time`, `Position`) never expire for subscriber staleness.
- Run `just check`, `just api-diff --deny --changed=origin/main`, and `just test interop --all`.

Public API: none (behavior-only bug fix). Wire: aligns implementation with `drafts/draft-lcurley-moq-lite.md#expiration` and updates `drafts/draft-lcurley-moq-lite.md:960` (`SUBSCRIBE_OLD` relay settlement) to match.

## Required

- [Deliver every group of a finished track whole under any task order](/quest/0/finished-track-group-cut.md) - [PR #13741](https://github.com/moq-dev/moq/pull/13741) touches overlapping `cursor.rs` and `lite/publisher` paths; land it first to avoid churn

## Closes

- [#13862](https://github.com/moq-dev/moq/issues/13862)

## Related

- [Start live joins with finite max_age at live edge minus max_age over history handlers](/quest/0.22.0/live-join-history-cutoff.md) - computes `live_time` cutoffs for bounded live joins and interacts with which edge bounds `max_age`
- [Remove wire Min Age, rename subscriber Max Age to Max Delay, and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - renames subscriber `Max Age` to `Max Delay` on `moq-lite-08-wip`
