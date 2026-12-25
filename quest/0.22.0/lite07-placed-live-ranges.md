# [M] Use a lite-07 live range's placed start everywhere

## Goal

A `lite-07` publisher in Rust (`rs/moq-net`) and JS (`js/net`) answers, accounts for, and cuts groups by where each live range was actually placed, so every in-range start is named (`SUBSCRIBE_OLD` / `SUBSCRIBE_SKIP`), a finished bounded subscription closes after FIN, and a range never cuts a group it does not cover.

Boundaries:

- Applies to both Rust (`rs/moq-net`) and JS (`js/net`) per `AGENTS.md` Cross-Package Sync, and updates `drafts/draft-lcurley-moq-lite.md` in the same PR.
- No public API or breaking wire changes (`phase = "additive"`, `just api-diff --deny --changed=origin/main` passes); per the 2026-12-25 decision recorded in [start-placement](/quest/0.22.0/cache-oracle-bugs/start-placement.md), that quest owns changing `report_starts`, `#reportStarts`, and `drafts/draft-lcurley-moq-lite.md:831` to stop using `Joined` answers to place `Time` starts, so this quest leaves them alone.

## Plan

Decided (triage of [moq-dev/moq#13863](https://github.com/moq-dev/moq/issues/13863), [moq-dev/moq#13864](https://github.com/moq-dev/moq/issues/13864), and [moq-dev/moq#13865](https://github.com/moq-dev/moq/issues/13865)): ✅ combine all three bugs into one quest because they share one underlying invariant (`lite-07` publishers must treat every live range, `Live` and `Joined`, by its resolved/placed start across start answering, drop accounting, and frame-bound cuts), and fix Rust, JS, and the draft together (rejected: patching `TrackRun::name_skipped` in isolation for `#13865` without fixing `Joined` start answering; splitting three tightly coupled `lite-07` publisher bugs into separate PRs).

### 1. Start `Joined` ranges at their placed position (`#13863` and `#13865`)

`#13863` and `#13865` share one root cause: both Rust and JS raise a `Joined` range's `SUBSCRIBE_START` to where delivery starts (`from`) instead of answering from its placed position.

- **Rust (`rs/moq-net/src/lite/publisher/run.rs`)**:
  - In `Unstarted` (`run.rs:95-118`), `Unstarted::new` sets `joins: matches!(range.start, Start::Live { .. }) && !placed` and `time: range.time()` (which is `None` for `Start::Live`). Consequently `self.history()` is `false` for a `Joined` range (`placed == true`), and `Unstarted::start` (`run.rs:151-190`) falls through to `Placer::Source` (`SourceStart::At { floor, first }` -> `floor.max(from)`) and `Placer::Held` (`resolved.start.max(from)`).
  - Track placed joins explicitly on `Unstarted` (e.g. distinguish unplaced `Live` from pre-placed `Joined`) so a `Joined` range starts at its placed position (`resolved.start`, still respecting `SourceStart::Empty` / `resolved.end` bounds) under `Placer::Source`, `Placer::Held`, and `Placer::Upstream` rather than clamping up to `delivery.at()`.
  - Because `TrackRun::resolve` (`run.rs:2307-2314`) and `TrackRun::report_started` (`run.rs:1035-1055`) lower delivery to any non-history range answered below `from`, starting `Joined` at its placed position fixes both bugs from one change without hacking `TrackRun::name_skipped` (`run.rs:2341-2405`):
    - For `#13863`: `Joined(1, 0, Max Age 1000 ms)` answers `SUBSCRIBE_START` `1` and names already-expired groups `1..3` in `SUBSCRIBE_OLD` (matching `Live`).
    - For `#13865`: `Joined(0, 0, no max age)..Position(5, 0)` beside `Position(6, 0)..Position(7, 0)` answers `SUBSCRIBE_START` `0` (lowering `from` from `6` to `0`), `name_skipped` forwards `SUBSCRIBE_SKIP 0..5`, and close-after-FIN (`run.rs:1558-1575`) observes `self.track.told_covered(self.floor)` and FINs immediately.
- **JS (`js/net/src/lite/publisher.ts`)**:
  - In `asked` (`publisher.ts:828-834`), `joins` is set only for `range.start?.live` and `time` omits `range.start?.joined`, so `rangeStart` (`publisher.ts:2195-2218`) likewise clamps `Joined` up to `from` in both `on.kind === "source"` and `on.kind === "held"`.
  - Mirror Rust: distinguish pre-placed `Joined` on `Asked` so `rangeStart` keeps its placed `range.start` (respecting `source.kind === "empty"` and `range.end`), and push answered `Joined` ranges onto the `joined` queue (`publisher.ts:2265,2467,2924-2937`) so already-expired groups from the placed start are named in `SUBSCRIBE_OLD` (and skipped starts in `#13865` are named in `SUBSCRIBE_SKIP` and FIN immediately).

### 2. Compute frame starts and stops from resolved placements (`#13864`)

- **Rust (`rs/moq-net/src/lite/publisher/subscribe.rs`, `run.rs`)**:
  - `first_frames` (`subscribe.rs:988-1017`) and `stops` (`subscribe.rs:1025-1033`) read each range's start with `range.time()`, which returns `None` for every `Start::Live` (`Live` and `Joined`), and are computed only in `Bounds::new` (`subscribe.rs:919-920`) and `TrackRun::edit` (`run.rs:811-817`).
  - Pass resolved range placements from `self.track.resolved_keys(...)` (not only `self.requested.placed`, which omits ordinary `Live` ranges) together with static bounds into `first_frames` and `stops`:
    - Use each placed live range's resolved start so a `Live` or `Joined` range placed past a group does not count as covering it and suppress another range's Position `End`.
    - Exclude ranges that resolved to no group (e.g. a `Live` range whose placement landed at or past its own `End`, or answered `start: None`) so they never impose a Position `End` cut on an in-flight group.
    - While a range with a Position `End` is still unplaced, do not let its unplaced `End` cut an in-flight group prematurely.
    - Recompute `self.frames.first`, `self.frames.stops`, and publish `self.ctx.outcomes.set_stops(&self.frames.stops)` whenever `self.track.placements()` advances or live ranges resolve (not only on `SUBSCRIBE` / `SUBSCRIBE_UPDATE`).
  - Keep `first_frames_matches_a_scan_of_every_range` (`rs/moq-net/src/lite/publisher/serve_group_test.rs:365`) updated to cover resolved starts and empty placements.
- **JS (`js/net/src/lite/subscribe.ts`, `js/net/src/lite/publisher.ts`)**:
  - `rangeBounds` (`subscribe.ts:608-613`) already reads `range.start?.joined?.absolute` (so JS `Joined` is already right), but returns `from = undefined` for `Live`. Moreover, `bounds.stops` is initialized from raw `positionStops(msg.ranges)` (`publisher.ts:1492`) and updated on `SUBSCRIBE_UPDATE` (`publisher.ts:1722`) before placement, letting `serveGroup` (`publisher.ts:3760-3771,3812-3815`) FIN an in-flight group on an unplaced `Live` range's Position `End`.
  - Pass `hooks.servingResolvedKeys(track, ids)` into `positionFrames` / `positionStops` (`subscribe.ts:718-778`):
    - Use each resolved `Live` range's placed start when counting covering ranges, and omit any range resolved to no group.
    - Never emit a stop from an unplaced `Live` range's Position `End` before that range is placed, so `serveGroup` never FINs a stream early before placement.
    - Recompute and update `bounds.starts` / `bounds.stops` whenever live placements resolve, not only when decoding `SUBSCRIBE` / `SUBSCRIBE_UPDATE`.

### 3. Update the specification (`drafts/draft-lcurley-moq-lite.md`)

- Under `0x4` **Joined** (`drafts/draft-lcurley-moq-lite.md:827`): specify that `Joined` keeps its placed start position and already-expired groups from there are named in `SUBSCRIBE_OLD` (mirroring `0x3` **Live** at `:825`). Per the 2026-12-25 decision in [start-placement](/quest/0.22.0/cache-oracle-bugs/start-placement.md), the relay caching rule at `:831` is moving to exclude all `Joined` answers (not only `Max Age`-limited ones) from placing another reader's `Time` start, so do not re-assert the old unlimited-`Joined` exception here.
- Under **Position `End`** (`drafts/draft-lcurley-moq-lite.md:834`): specify that a Position `End` cuts only groups its own Range covers; a Range that does not cover a group (including a `Live` or `Joined` Range placed past it or resolving to no Group) neither suppresses nor imposes a cut on that group.

### 4. Regression tests and verification

- Add matching deterministic Rust (`rs/moq-net/src/lite/publisher/tests.rs` / `serve_group_test.rs`) and JS (`js/net/src/lite/publisher.test.ts`) regression tests reproducing each issue before the fix:
  - `#13863`: `Joined(1, 0, Max Age 1000 ms)` with groups 1..3 aged 5 s behind 4..5 answers `SUBSCRIBE_START` `1` and names `1..3` in `SUBSCRIBE_OLD` (both append-only and fill-backed, and under `Placer::Source` and `Placer::Held`).
  - `#13865`: `Joined(0, 0, no max age)..Position(5, 0)` beside `Position(6, 0)..Position(7, 0)` on a track with groups 5 and 6 (0..5 skipped) with immediate subscriber FIN sends `SUBSCRIBE_SKIP 0..5` and FINs at once.
  - `#13864`: both directions: (a) `Position(1, 0)..Position(2, 1)` + `Joined(3, 0)..None` (and placed `Live` at 3) cuts group 2 at frame 1 with FIN and no `GROUP_END`; (b) in-flight group 2 replaced by `Live(Min Age 0, no max age)..Position(2, 1)` (resolving past its own end to no group) continues to `GROUP_END`, including when placement happens asynchronously after the update.
- Run `just check`, `just api-diff --deny --changed=origin/main`, and `just test interop --all`.

Public API: none (behavior-only bug fix). Wire: draft clarification only, compatible with published `moq-lite-07` peers.

## Closes

- [#13863](https://github.com/moq-dev/moq/issues/13863)
- [#13864](https://github.com/moq-dev/moq/issues/13864)
- [#13865](https://github.com/moq-dev/moq/issues/13865)

## Related

- [Fix Time, Oldest, and Live start placement across Rust, JS, and the lite draft](/quest/0.22.0/cache-oracle-bugs/start-placement.md) - settles the 2026-12-25 rule stopping `Joined` answers from placing `Time` starts
- [Start live joins with finite max_age at live edge minus max_age over history handlers](/quest/0.22.0/live-join-history-cutoff.md) - sibling live-join placement work in `rs/moq-net` and `js/net`
- [Remove wire Min Age, rename subscriber Max Age to Max Delay, and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - `0.23` wire cleanup of `Anchor::Live` and `Max Delay` naming
