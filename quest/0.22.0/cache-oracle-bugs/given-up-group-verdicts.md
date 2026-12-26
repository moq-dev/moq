# [M] Name given-up groups accurately once with the right cause

## Goal

A relay names every undelivered group in a subscription accurately once using the required message (`SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, or `SUBSCRIBE_OLD`) and never stalls on partial drops. Keep the cases from [#14202](https://github.com/moq-dev/moq/issues/14202) passing without exceptions in the cache oracle.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny --changed=origin/main` passes) with no public API or wire changes (`drafts/draft-lcurley-moq-lite.md:913-914,958` already specifies `SUBSCRIBE_DROP` when a reader sets no finite `Max Age`).

## Plan

### Verified code locations (`origin/main`)

- `rs/moq-net/src/model/track/expiry.rs:164-168` (`Drift::named_for`) and `rs/moq-net/src/lite/subscribe.rs:1460-1482` (`SubscribeResponse::given_up`), mirrored in `js/net/src/track.ts:5502-5505` (`namedFor`) and `js/net/src/lite/subscribe.ts:1878-1899` (`givenUp`): `Drift::named_for` stamps the publisher's `max_age` bound onto a `Stale::MaxAge` verdict (`Hole::Old { max_age: Some(bound) }`), so `SubscribeResponse::given_up` emits `SUBSCRIBE_OLD` even when the reader set no finite `Max Age` (`hole` at `run.rs:1878-1889` only handles unjudged verdicts). `drafts/draft-lcurley-moq-lite.md:913-914,958` requires `SUBSCRIBE_DROP`. Fix both Rust and JS together per `AGENTS.md` Cross-Package Sync.

### Regression coverage

[#14230](https://github.com/moq-dev/moq/pull/14230) removed the following two cases from the Rust oracle's `KNOWN` list. Verify the verdicts in both implementations.

1. `drop_past_publisher_max_age`: a reader with no finite `Max Age` is told `SUBSCRIBE_OLD` where `drafts/draft-lcurley-moq-lite.md` requires `SUBSCRIBE_DROP`.
2. `partly_received_drop`: a drop is received only in part and the rest never settles.

[#14272](https://github.com/moq-dev/moq/pull/14272) removed the final exception, `verdict_outside_what_was_given_up`, which checks that verdicts stay within the groups given up.

[PR #14121](https://github.com/moq-dev/moq/pull/14121) fixed `told_drop_widened` and `written_off_group_evicted` in the Rust publisher: a drop widened over a group's span no longer names starts already told. `spanEnd` in `forward` in `js/net/src/lite/publisher.ts` widens without that check; confirm whether it repeats a verdict and fix it here if so.

The earlier commits from closed [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) referenced in [#14202](https://github.com/moq-dev/moq/issues/14202) are against an older `main`; re-derive clean fixes against current `main`.

### Verification

- Confirm the regression cases still pass with the cache oracle.
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add focused unit tests in `rs/moq-net/src/lite/publisher/`, `rs/moq-net/src/model/track/`, and `js/net/` covering `Publisher Max Age` -> `SUBSCRIBE_DROP` (in both Rust and JS), partial drops, and `Misses` verdict invariants.
- Run `just check`, `just api-diff --deny --changed=origin/main`, and `just test interop --all`.

Public API: none. Wire: none.

## Closes

- [#14202](https://github.com/moq-dev/moq/issues/14202)

## Related

- [Fix Time, Oldest, and Live start placement across Rust, JS, and the lite draft](/quest/0.22.0/cache-oracle-bugs/start-placement.md) - shares `rs/moq-net/src/lite/publisher/run.rs`
