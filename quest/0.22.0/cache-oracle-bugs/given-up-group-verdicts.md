# [M] Name given-up groups accurately once with the right cause

## Goal

A relay names every undelivered group in a subscription accurately once using the required message (`SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, or `SUBSCRIBE_OLD`) and never stalls on partial drops, live-feed-expired history, or `Misses` verdict-set invariant violations. All 6 cases from [#14202](https://github.com/moq-dev/moq/issues/14202) pass and are removed from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs`.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny --changed=origin/main` passes) with no public API or wire changes (`drafts/draft-lcurley-moq-lite.md:913-914,958` already specifies `SUBSCRIBE_DROP` when a reader sets no finite `Max Age`).

## Plan

### Verified code locations (`origin/main`)

- `rs/moq-net/src/lite/publisher/run.rs:1837-1852` (`forward_range`): widens non-skip drops via `range.start..self.track.span_end(range.end)` and buffers the whole widened range without subtracting already-told ranges, breaking the "named once" rule (both `told_drop_widened` and `written_off_group_evicted` violate this rule).
- `rs/moq-net/src/model/track/expiry.rs:164-168` (`Drift::named_for`) and `rs/moq-net/src/lite/subscribe.rs:1460-1482` (`SubscribeResponse::given_up`), mirrored in `js/net/src/track.ts:5502-5505` (`namedFor`) and `js/net/src/lite/subscribe.ts:1878-1899` (`givenUp`): `Drift::named_for` stamps the publisher's `max_age` bound onto a `Stale::MaxAge` verdict (`Hole::Old { max_age: Some(bound) }`), so `SubscribeResponse::given_up` emits `SUBSCRIBE_OLD` even when the reader set no finite `Max Age` (`hole` at `run.rs:1878-1889` only handles unjudged verdicts). `drafts/draft-lcurley-moq-lite.md:913-914,958` requires `SUBSCRIBE_DROP`. Fix both Rust and JS together per `AGENTS.md` Cross-Package Sync.
- `rs/moq-net/src/model/track/miss.rs:2752`: debug assertion `within("a verdict is given up", &verdicts, &self.given_up)` fires when `skipped` or `stale` verdicts fall outside `self.given_up` (`verdict_outside_what_was_given_up`).

### Cases to fix (6 cases in `vectors/cache-oracle/cases/`)

1. `told_drop_widened`: a drop already told is told again as part of a wider one.
2. `written_off_group_evicted`: an evicted group the reader already gave up is fetched and named again (also breaks the "named twice" rule).
3. `drop_past_publisher_max_age`: a reader with no finite `Max Age` is told `SUBSCRIBE_OLD` where `drafts/draft-lcurley-moq-lite.md` requires `SUBSCRIBE_DROP`.
4. `partly_received_drop`: a drop is received only in part and the rest never settles.
5. `history_a_live_feed_gave_up`: a history range never gets a group that a live feed of the same track gave up as old.
6. `verdict_outside_what_was_given_up`: trips the debug assertion `"a verdict is given up: .. is outside .."` in `rs/moq-net/src/model/track/miss.rs:2752`.

The earlier commits from closed [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) referenced in [#14202](https://github.com/moq-dev/moq/issues/14202) are against an older `main`; re-derive clean fixes against current `main`.

### Verification

- Delete all 6 entries from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs` and confirm:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add focused unit tests in `rs/moq-net/src/lite/publisher/`, `rs/moq-net/src/model/track/`, and `js/net/` covering widened drop subtraction, `Publisher Max Age` -> `SUBSCRIBE_DROP` (in both Rust and JS), evicted written-off groups, partial drops, history beside live-expired groups, and `Misses` verdict invariants.
- Run `just check`, `just api-diff --deny --changed=origin/main`, and `just test interop --all`.

Public API: none. Wire: none.

## Required

- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - lands the cache oracle harness and `vectors/cache-oracle/cases/` fixtures

## Closes

- [#14202](https://github.com/moq-dev/moq/issues/14202)

## Related

- [Prevent unplaced reads from stalling or hiding held groups on the same track](/quest/0.22.0/cache-oracle-bugs/unplaced-read-interference.md) - shares `rs/moq-net/src/model/track/miss.rs`
- [Fix Time, Oldest, and Live start placement across Rust, JS, and the lite draft](/quest/0.22.0/cache-oracle-bugs/start-placement.md) - shares `rs/moq-net/src/lite/publisher/run.rs`
- [Replay moq-net cache-oracle cases against the @moq/net reader](/quest/0.22.0/js-net-oracle-case-replay.md) - replays the shared oracle cases in `@moq/net`
